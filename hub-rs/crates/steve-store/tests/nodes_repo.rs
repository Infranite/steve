mod common;
use common::*;
use steve_store::StoreError;
use steve_store::nodes::*;
use steve_store::testkit::SqliteFixtures;

fn node<'a>(id: &'a str, key: &'a [u8; 32], fp: &'a str) -> NewNode<'a> {
    NewNode {
        node_id: id,
        name: "laptop",
        pubkey: key,
        fingerprint: fp,
    }
}

#[test]
fn a_code_is_claimed_once_and_only_in_time() {
    let t = fresh();
    let s = &t.store;
    s.write::<_, StoreError>(|tx| create_pairing(tx, "h1", "u1", 100, 200))
        .unwrap();
    let k = [7u8; 32];
    // expired
    let late = s
        .write::<_, StoreError>(|tx| claim_pairing(tx, "h1", &node("n1", &k, "f1"), 200))
        .unwrap();
    assert_eq!(late, None);
    let won = s
        .write::<_, StoreError>(|tx| claim_pairing(tx, "h1", &node("n1", &k, "f1"), 150))
        .unwrap();
    assert_eq!(won.as_deref(), Some("u1"));
    let again = s
        .write::<_, StoreError>(|tx| claim_pairing(tx, "h1", &node("n2", &[8; 32], "f2"), 151))
        .unwrap();
    assert_eq!(again, None, "used");
    let garbage = s
        .write::<_, StoreError>(|tx| claim_pairing(tx, "nope", &node("n3", &[9; 32], "f3"), 151))
        .unwrap();
    assert_eq!(garbage, None);
    let n = s.read(|c| get(c, "n1")).unwrap().unwrap();
    assert_eq!(
        (n.state.as_str(), n.owner.as_str(), n.generation),
        ("pending", "u1", 0)
    );
    assert_eq!(n.pubkey, k.to_vec());
}

#[test]
fn only_live_nodes_link_and_each_link_is_a_new_generation() {
    let t = fresh();
    let s = &t.store;
    s.write::<_, StoreError>(|tx| {
        create_pairing(tx, "h1", "u1", 1, 1000)?;
        claim_pairing(tx, "h1", &node("n1", &[1; 32], "f1"), 2)?;
        Ok(())
    })
    .unwrap();
    let link = |inc| {
        s.write::<_, StoreError>(|tx| begin_link(tx, "n1", inc, 5))
            .unwrap()
    };
    assert!(link(1).is_none(), "pending");
    // only the owner confirms
    assert!(
        !s.write::<_, StoreError>(|tx| set_state(tx, "n1", "u2", "pending", "active"))
            .unwrap()
    );
    assert!(
        s.write::<_, StoreError>(|tx| set_state(tx, "n1", "u1", "pending", "active"))
            .unwrap()
    );
    let a = link(1).unwrap();
    assert_eq!(
        (a.generation, a.paused, a.previous_incarnation),
        (1, false, None)
    );
    let b = link(2).unwrap();
    assert_eq!((b.generation, b.previous_incarnation), (2, Some(1)));
    assert!(
        s.write::<_, StoreError>(|tx| set_state(tx, "n1", "u1", "active", "paused"))
            .unwrap()
    );
    assert!(link(2).unwrap().paused);
    assert!(
        !s.write::<_, StoreError>(|tx| revoke(tx, "n1", "u2", 9))
            .unwrap()
    );
    assert!(
        s.write::<_, StoreError>(|tx| revoke(tx, "n1", "u1", 9))
            .unwrap()
    );
    assert_eq!(
        s.read(|r| steve_store::node_directory::link_state(r, "n1"))
            .unwrap(),
        Some((4, "revoked".into()))
    );
    assert!(link(3).is_none(), "revoked");
    assert!(s.read(|r| list_live(r)).unwrap().is_empty());
    assert_eq!(s.read(|c| list_for_owner(c, "u1")).unwrap().len(), 1);
    s.write::<_, StoreError>(|tx| audit(tx, Some("n1"), Some("u1"), "revoke", None, 9))
        .unwrap();
}

#[test]
fn node_capacity_is_persistent_owner_configuration_not_registration_state() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            create_pairing(tx, "capacity", "u1", 1, 1000)?;
            claim_pairing(tx, "capacity", &node("n1", &[5; 32], "capacity-fp"), 2)?;
            assert_eq!(get(tx, "n1")?.unwrap().max_sessions, 32);
            assert!(!set_max_sessions(tx, "n1", "u2", 64)?);
            assert!(!set_max_sessions(tx, "n1", "u1", 0)?);
            assert!(!set_max_sessions(tx, "n1", "u1", 257)?);
            assert!(set_max_sessions(tx, "n1", "u1", 64)?);
            assert_eq!(steve_store::runtime::session_limit(tx, "n1")?, 64);
            assert!(set_state(tx, "n1", "u1", "pending", "active")?);
            assert_eq!(get(tx, "n1")?.unwrap().max_sessions, 64);
            revoke(tx, "n1", "u1", 4)?;
            assert!(!set_max_sessions(tx, "n1", "u1", 32)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_nodes_own_choice_of_owner_context_overrides_the_hub_default() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            create_pairing(tx, "ctx", "u1", 1, 1000)?;
            claim_pairing(tx, "ctx", &node("n1", &[6; 32], "ctx-fp"), 2)?;
            assert_eq!(get(tx, "n1")?.unwrap().owner_context, None);
            // nothing set anywhere: on, the harness's own behavior
            assert!(owner_context_default(tx)?);
            assert!(owner_context(tx, "n1")?);
            assert!(owner_context(tx, "unknown")?);
            set_owner_context_default(tx, false, 3)?;
            assert!(!owner_context(tx, "n1")?, "the Hub turned it off");
            assert!(
                !set_owner_context(tx, "n1", "u2", Some(true))?,
                "not theirs"
            );
            assert!(set_owner_context(tx, "n1", "u1", Some(true))?);
            assert_eq!(get(tx, "n1")?.unwrap().owner_context, Some(true));
            assert!(owner_context(tx, "n1")?, "the Node's own choice wins");
            set_owner_context_default(tx, true, 4)?;
            assert!(set_owner_context(tx, "n1", "u1", Some(false))?);
            assert!(
                !owner_context(tx, "n1")?,
                "off on this Node though on by default"
            );
            assert!(set_owner_context(tx, "n1", "u1", None)?);
            assert!(owner_context(tx, "n1")?, "back to the Hub's default");
            revoke(tx, "n1", "u1", 4)?;
            assert!(!set_owner_context(tx, "n1", "u1", Some(false))?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn multi_tag_node_matching_and_active_session_count() {
    let t = fresh();
    let s = &t.store;
    s.write::<_, StoreError>(|tx| {
        set_tags(tx, "local", &["linux".into(), "gpu".into()])?;
        set_tags(tx, "mbp", &["macos".into(), "build".into()])?;
        set_tags(tx, "mini", &["macos".into(), "gpu".into(), "build".into()])?;
        assert_eq!(
            with_all_tags(tx, &["macos".into(), "build".into()])?,
            vec!["mbp", "mini"]
        );
        assert_eq!(
            with_all_tags(tx, &["gpu".into(), "macos".into()])?,
            vec!["mini"]
        );
        assert!(with_all_tags(tx, &["linux".into(), "macos".into()])?.is_empty());

        // Invalid tag rejects without wiping existing tags.
        assert!(set_item_tags(
            tx,
            "ST-1",
            &["macos".into(), "build".into()]
        )?);
        assert!(!set_item_tags(tx, "ST-1", &["bad tag!".into()])?);
        assert_eq!(item_tags(tx, "ST-1")?, vec!["build", "macos"]);
        Ok(())
    })
    .unwrap();

    // Active sessions on a Node exclude ended sessions and released runtime rows.
    t.store
        .fixture_write(|c| {
            c.execute_batch(
                r#"INSERT INTO items(id, workspace_id, no, title, bot_id, phase, created, updated)
                     VALUES ('ST-1', 'default', 1, 'Item', NULL, 'active', 1, 1);
                   INSERT INTO sessions(id, workspace_id, item_id, no, bot_id, harness, cwd, source, device_id, status, created, updated)
                     VALUES ('s_open', 'default', 'ST-1', 1, NULL, 'claude-code', '/tmp/1', 'Steve', 'hub', 'idle', 1, 1),
                            ('s_rel', 'default', 'ST-1', 2, NULL, 'claude-code', '/tmp/2', 'Steve', 'hub', 'idle', 1, 1),
                            ('s_end', 'default', 'ST-1', 3, NULL, 'claude-code', '/tmp/3', 'Steve', 'hub', 'ended', 1, 1);
                   INSERT INTO runtime_sessions(session_id, node_id, workspace_ref, node_session_id, config_revision, phase, updated)
                     VALUES ('s_open', 'mbp', '{}', 's_open', 'r', 'unopened', 1),
                            ('s_rel', 'mbp', '{}', 's_rel', 'r', 'released', 1),
                            ('s_end', 'mbp', '{}', 's_end', 'r', 'active', 1);"#,
            )?;
            Ok(())
        })
        .unwrap();
    let active = s
        .read(|r| steve_store::runtime::active_sessions_on_node(r, "mbp"))
        .unwrap();
    assert_eq!(active, 1);
}

#[test]
fn policy_audit_ingest_is_idempotent_and_lists_newest_first() {
    use steve_types::devices::{
        NodePolicyAuditAction, NodePolicyAuditEntry, NodePolicyAuditPath, NodePolicyKey,
    };

    let t = fresh();
    let s = &t.store;
    let first = NodePolicyAuditEntry {
        id: "pa_first".into(),
        at: 1000,
        action: NodePolicyAuditAction::PasskeyEnroll,
        path: NodePolicyAuditPath::HostApprove,
        actor: Some("u1".into()),
        passkey_id: Some("npk_1".into()),
        passkey_label: Some("MacBook".into()),
        passkey_fingerprint: Some("sha256:abcd".into()),
        key: None,
        from_value: None,
        to_value: None,
        summary: Some("MacBook (steve.example.dev)".into()),
    };
    let second = NodePolicyAuditEntry {
        id: "pa_second".into(),
        at: 2000,
        action: NodePolicyAuditAction::Relax,
        path: NodePolicyAuditPath::WebPasskey,
        actor: Some("u1".into()),
        passkey_id: Some("npk_1".into()),
        passkey_label: Some("MacBook".into()),
        passkey_fingerprint: Some("sha256:abcd".into()),
        key: Some(NodePolicyKey::Exec),
        from_value: Some("false".into()),
        to_value: Some("true".into()),
        summary: Some("exec=on".into()),
    };
    let third = NodePolicyAuditEntry {
        id: "pa_third".into(),
        at: 3000,
        action: NodePolicyAuditAction::Tighten,
        path: NodePolicyAuditPath::WebDirect,
        actor: Some("u1".into()),
        passkey_id: None,
        passkey_label: None,
        passkey_fingerprint: None,
        key: Some(NodePolicyKey::Exec),
        from_value: Some("true".into()),
        to_value: Some("false".into()),
        summary: Some("exec=off".into()),
    };

    s.write::<_, StoreError>(|tx| {
        assert!(audit_policy_entry_if_absent(tx, "n1", &first)?);
        // Re-ingesting the same entry id must be an idempotent no-op.
        assert!(!audit_policy_entry_if_absent(tx, "n1", &first)?);
        assert!(audit_policy_entry_if_absent(tx, "n1", &second)?);
        assert!(audit_policy_entry_if_absent(tx, "n1", &third)?);
        assert!(!audit_policy_entry_if_absent(tx, "n1", &second)?);
        Ok(())
    })
    .unwrap();

    let all = s.read(|r| list_audit(r, "n1", 10)).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].at, 3000);
    assert_eq!(all[0].what, "policy_tighten");
    assert_eq!(all[1].at, 2000);
    assert_eq!(all[1].what, "policy_relax");
    assert_eq!(all[2].at, 1000);
    assert_eq!(all[2].what, "policy_passkey_enroll");

    // Same timestamp collision with distinct entry ids is still preserved without deduplicating away.
    let same_ts = NodePolicyAuditEntry {
        id: "pa_third_b".into(),
        at: 3000,
        action: NodePolicyAuditAction::PasskeyRevoke,
        path: NodePolicyAuditPath::WebDirect,
        actor: Some("u1".into()),
        passkey_id: Some("npk_1".into()),
        passkey_label: Some("MacBook".into()),
        passkey_fingerprint: Some("sha256:abcd".into()),
        key: None,
        from_value: None,
        to_value: None,
        summary: Some("MacBook".into()),
    };
    s.write::<_, StoreError>(|tx| {
        assert!(audit_policy_entry_if_absent(tx, "n1", &same_ts)?);
        Ok(())
    })
    .unwrap();

    let limited = s.read(|r| list_audit(r, "n1", 2)).unwrap();
    assert_eq!(limited.len(), 2);
}
