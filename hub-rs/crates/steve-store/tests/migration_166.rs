//! 166: detach github_app bot accounts from the workspace self-org party onto dedicated bot
//! parties, clear cross-platform `org_party_id` on GitHub connections, and project structured
//! `tenant_kind` / `tenant_name` facts fail-closed.

use rusqlite::Connection;
use steve_channel_api::{CapabilityGapReason, CapabilityState, ChannelCapabilities, TenantInfo};
use steve_store::connections::v2::{save_state, tenant_facts_for_connections};
use steve_store::{NoPublisher, Store, StoreError, db};

fn empty_caps() -> ChannelCapabilities {
    let unavail = CapabilityGapReason::PlatformUnsupported;
    ChannelCapabilities {
        threads: CapabilityState::unavailable(unavail.clone()),
        reply_quote: CapabilityState::unavailable(unavail.clone()),
        rich_text: CapabilityState::unavailable(unavail.clone()),
        attachments: CapabilityState::unavailable(unavail.clone()),
        cards: CapabilityState::unavailable(unavail.clone()),
        editing: CapabilityState::unavailable(unavail.clone()),
        deletion: CapabilityState::unavailable(unavail.clone()),
        reactions: CapabilityState::unavailable(unavail.clone()),
        read_state: CapabilityState::unavailable(unavail.clone()),
        history: CapabilityState::unavailable(unavail.clone()),
        audience: CapabilityState::unavailable(unavail.clone()),
        interactivity: CapabilityState::unavailable(unavail.clone()),
        signals: CapabilityState::unavailable(unavail.clone()),
        native_links: CapabilityState::unavailable(unavail.clone()),
        directory: CapabilityState::unavailable(unavail.clone()),
        live_turn: CapabilityState::unavailable(unavail),
    }
}

#[test]
fn migration_166_detaches_github_app_bots_from_self_org_and_clears_github_org_party() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("-- 166: detach"))
        .expect("migration 166 registered");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(v INTEGER NOT NULL);
         CREATE TABLE schema_compat(min_reader INTEGER NOT NULL);",
    )
    .unwrap();
    for (i, migration) in db::MIGRATIONS[..before].iter().enumerate() {
        if i == 119 {
            for table in ["bots", "sessions"] {
                let present: bool = c
                    .query_row(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'reasoning_effort')"
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if !present {
                    c.execute_batch(&format!(
                        "ALTER TABLE {table} ADD COLUMN reasoning_effort TEXT"
                    ))
                    .unwrap();
                }
            }
        }
        c.execute_batch(migration).unwrap();
        if i + 1 == 122 {
            c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
        }
    }

    c.execute_batch(&format!(
        r#"INSERT INTO schema_version VALUES({before});
           INSERT INTO schema_compat VALUES({before});
           INSERT INTO workspaces(id, name, created) VALUES('default', 'Fixture', 1);
           INSERT INTO parties(id, workspace_id, type, name, contact_kind, org_kind, created_by, created, updated)
             VALUES
               ('p_me', 'default', 'person', 'Owner', NULL, NULL, 'owner', 1, 1),
               ('p_other', 'default', 'person', 'Maintainer', NULL, NULL, 'owner', 1, 1),
               ('p_self_org', 'default', 'org', 'Acme Enterprise', NULL, 'self', 'owner', 1, 1);
           INSERT INTO systems(id, workspace_id, name, kind, family, created)
             VALUES
               ('github', 'default', 'GitHub', 'code', 'github', 1),
               ('feishu', 'default', 'Feishu', 'comm', 'feishu', 1),
               ('feishu_tenant', 'default', 'Feishu Tenant', 'comm', 'other', 1);
           INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated)
             VALUES
               ('acc_gh1', 'default', 'github', 'github', 'p_self_org', 'app_bot', 'steve-one[bot]', 'steve-one[bot]', 'steve-one[bot]', 'connect', 10, 10),
               ('acc_gh2', 'default', 'github', 'github', 'p_self_org', 'app_bot', 'steve-two[bot]', 'steve-two[bot]', 'steve-two[bot]', 'connect', 20, 20),
               ('acc_gh_disconnected', 'default', 'github', 'github', 'p_self_org', 'app_bot', 'steve-old[bot]', 'steve-old[bot]', 'steve-old[bot]', 'connect', 15, 15),
               ('acc_pat', 'default', 'github', 'github', 'p_me', 'personal', 'octo-user', 'octo-user', 'Octo User', 'connect', 25, 25),
               ('acc_fs', 'default', 'feishu', 'feishu', 'p_self_org', 'app_bot', 'cli_123', 'Feishu Bot', 'Feishu Bot', 'connect', 30, 30),
               ('acc_fs_tenant', 'default', 'feishu_tenant', 'other', 'p_self_org', 'other', 'tenant_key_1', 'Acme Enterprise', 'Acme Enterprise', 'sync', 5, 5);
           INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, config, org_party_id, created_by, created, updated)
             VALUES
               ('con_gh1', 'default', 'acc_gh1', 'github_app', 'credential', 'ok', '[]', '{{"account_login":"acme-labs"}}', 'p_self_org', 'owner', 10, 10),
               ('con_gh2', 'default', 'acc_gh2', 'github_app', 'credential', 'ok', '[]', '{{"account_login":"octo-dev"}}', NULL, 'owner', 20, 20),
               ('con_pat', 'default', 'acc_pat', 'github_pat', 'credential', 'ok', '[]', '{{}}', 'p_self_org', 'owner', 25, 25),
               ('con_fs', 'default', 'acc_fs', 'feishu_app', 'credential', 'ok', '[]', '{{"plugin_id":"openlark"}}', 'p_self_org', 'owner', 30, 30);
           INSERT INTO stewards(workspace_id, object_type, object_id, person_id, role, source, confidence, status, created, updated)
             VALUES
               ('default', 'connection', 'con_gh1', 'p_me', 'owner', 'connect', 1, 'confirmed', 10, 10),
               ('default', 'connection', 'con_gh1', 'p_other', 'maintainer', 'connect', 1, 'confirmed', 10, 10),
               ('default', 'connection', 'con_gh2', 'p_me', 'owner', 'connect', 1, 'confirmed', 20, 20);"#,
    ))
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    let c = Connection::open(&path).unwrap();
    for (acc_id, expected_party, expected_name, expected_owner_stewards) in [
        ("acc_gh1", "pt_ghbot_acc_gh1", "steve-one[bot]", 1),
        ("acc_gh2", "pt_ghbot_acc_gh2", "steve-two[bot]", 1),
        (
            "acc_gh_disconnected",
            "pt_ghbot_acc_gh_disconnected",
            "steve-old[bot]",
            0,
        ),
    ] {
        let (party_id, ptype, pname, contact_kind, org_kind, revision): (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
        ) = c
            .query_row(
                "SELECT a.party_id, p.type, p.name, p.contact_kind, p.org_kind, a.revision
                 FROM accounts a JOIN parties p ON p.id = a.party_id
                 WHERE a.id = ?",
                [acc_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(party_id, expected_party);
        assert_eq!(ptype, "contact");
        assert_eq!(pname, expected_name);
        assert_eq!(contact_kind.as_deref(), Some("bot"));
        assert_eq!(org_kind, None);
        assert_eq!(revision, 2);

        let steward_count: i64 = c
            .query_row(
                "SELECT count(*) FROM stewards
                 WHERE workspace_id = 'default'
                   AND object_type = 'party'
                   AND object_id = ?
                   AND person_id = 'p_me'
                   AND role = 'owner'
                   AND status = 'confirmed'",
                [expected_party],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(steward_count, expected_owner_stewards);

        // Only `role = 'owner'` stewards are copied onto the bot party.
        let non_owner_stewards: i64 = c
            .query_row(
                "SELECT count(*) FROM stewards
                 WHERE workspace_id = 'default'
                   AND object_type = 'party'
                   AND object_id = ?
                   AND role != 'owner'",
                [expected_party],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_owner_stewards, 0);
    }

    // Self-org remains intact and unrelated Feishu org binding is untouched, while both GitHub
    // connections have `org_party_id` cleared to NULL.
    let self_org_name: String = c
        .query_row(
            "SELECT name FROM parties WHERE id = 'p_self_org'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(self_org_name, "Acme Enterprise");

    let gh1_org: Option<String> = c
        .query_row(
            "SELECT org_party_id FROM connections WHERE id = 'con_gh1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let pat_org: Option<String> = c
        .query_row(
            "SELECT org_party_id FROM connections WHERE id = 'con_pat'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let fs_org: Option<String> = c
        .query_row(
            "SELECT org_party_id FROM connections WHERE id = 'con_fs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(gh1_org, None);
    assert_eq!(pat_org, None);
    assert_eq!(fs_org.as_deref(), Some("p_self_org"));

    let acc_fs_party: String = c
        .query_row(
            "SELECT party_id FROM accounts WHERE id = 'acc_fs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(acc_fs_party, "p_self_org");

    // Non-GitHub `feishu_tenant` sync account must remain untouched on `p_self_org`.
    let (fs_tenant_party, fs_tenant_rev): (String, i64) = c
        .query_row(
            "SELECT party_id, revision FROM accounts WHERE id = 'acc_fs_tenant'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(fs_tenant_party, "p_self_org");
    assert_eq!(fs_tenant_rev, 1);

    let fk_violations: i64 = c
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_violations, 0);

    // Re-running migration 166 must be completely idempotent (no new parties/stewards, no revision bump).
    let parties_before: i64 = c
        .query_row("SELECT count(*) FROM parties", [], |r| r.get(0))
        .unwrap();
    let stewards_before: i64 = c
        .query_row("SELECT count(*) FROM stewards", [], |r| r.get(0))
        .unwrap();
    c.execute_batch(db::MIGRATIONS[before]).unwrap();
    let parties_after: i64 = c
        .query_row("SELECT count(*) FROM parties", [], |r| r.get(0))
        .unwrap();
    let stewards_after: i64 = c
        .query_row("SELECT count(*) FROM stewards", [], |r| r.get(0))
        .unwrap();
    assert_eq!(parties_after, parties_before);
    assert_eq!(stewards_after, stewards_before);
    for (acc_id, expected_rev) in [
        ("acc_gh1", 2i64),
        ("acc_gh2", 2i64),
        ("acc_gh_disconnected", 2i64),
        ("acc_fs_tenant", 1i64),
    ] {
        let rev: i64 = c
            .query_row(
                "SELECT revision FROM accounts WHERE id = ?",
                [acc_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev, expected_rev, "revision changed on rerun for {acc_id}");
    }
    let fk_violations_after: i64 = c
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk_violations_after, 0);
    drop(c);

    // Verify batch `tenant_facts_for_connections` suppresses Personal tenant names fail-closed.
    store
        .write(|w| {
            let enterprise = TenantInfo::enterprise("acme-1", "Acme Enterprise");
            save_state(
                w,
                "default",
                "con_fs",
                steve_channel_api::AccountMode::Bot,
                &enterprise,
                Some("p_self_org"),
                &empty_caps(),
                100,
            )?;
            let mut personal = TenantInfo::personal();
            personal.name = Some("Personal Leak".into());
            save_state(
                w,
                "default",
                "con_pat",
                steve_channel_api::AccountMode::DelegatedUser,
                &personal,
                None,
                &empty_caps(),
                100,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    store
        .read(|r| {
            let facts =
                tenant_facts_for_connections(r, "default", &["con_fs", "con_pat", "con_gh1"])?;
            let fs = facts.get("con_fs").unwrap();
            assert!(!fs.is_personal());
            assert_eq!(fs.name.as_deref(), Some("Acme Enterprise"));

            let pat = facts.get("con_pat").unwrap();
            assert!(pat.is_personal());
            assert_eq!(pat.name, None);

            let gh = facts.get("con_gh1").unwrap();
            assert!(!gh.is_personal());
            assert_eq!(gh.name, None);
            Ok::<_, StoreError>(())
        })
        .unwrap();
}
