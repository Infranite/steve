mod common;
use common::*;
use steve_store::StoreError;
use steve_store::nodes::*;
use steve_store::testkit::SqliteFixtures;

const U1: &str = "usr_0000000000000001";
const U2: &str = "usr_0000000000000002";
const U_ADMIN: &str = "usr_00000000000000a1";
const U_MEMBER: &str = "usr_00000000000000b1";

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
    s.write::<_, StoreError>(|tx| create_pairing(tx, "h1", U1, 100, 200))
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
    assert_eq!(won.as_deref(), Some(U1));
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
        ("pending", U1, 0)
    );
    assert_eq!(n.pubkey, k.to_vec());
}

#[test]
fn only_live_nodes_link_and_each_link_is_a_new_generation() {
    let t = fresh();
    let s = &t.store;
    s.write::<_, StoreError>(|tx| {
        create_pairing(tx, "h1", U1, 1, 1000)?;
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
        !s.write::<_, StoreError>(|tx| set_state(tx, "n1", U2, "pending", "active"))
            .unwrap()
    );
    assert!(
        s.write::<_, StoreError>(|tx| set_state(tx, "n1", U1, "pending", "active"))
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
        s.write::<_, StoreError>(|tx| set_state(tx, "n1", U1, "active", "paused"))
            .unwrap()
    );
    assert!(link(2).unwrap().paused);
    assert!(
        !s.write::<_, StoreError>(|tx| revoke(tx, "n1", U2, 9))
            .unwrap()
    );
    assert!(
        s.write::<_, StoreError>(|tx| revoke(tx, "n1", U1, 9))
            .unwrap()
    );
    assert_eq!(
        s.read(|r| steve_store::node_directory::link_state(r, "n1"))
            .unwrap(),
        Some((4, "revoked".into()))
    );
    assert!(link(3).is_none(), "revoked");
    assert!(s.read(|r| list_live(r)).unwrap().is_empty());
    assert_eq!(s.read(|c| list_for_owner(c, U1)).unwrap().len(), 1);
    s.write::<_, StoreError>(|tx| audit(tx, Some("n1"), Some(U1), "revoke", None, 9))
        .unwrap();
}

#[test]
fn node_capacity_is_persistent_owner_configuration_not_registration_state() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            create_pairing(tx, "capacity", U1, 1, 1000)?;
            claim_pairing(tx, "capacity", &node("n1", &[5; 32], "capacity-fp"), 2)?;
            assert_eq!(get(tx, "n1")?.unwrap().max_sessions, 32);
            assert!(!set_max_sessions(tx, "n1", U2, 64)?);
            assert!(!set_max_sessions(tx, "n1", U1, 0)?);
            assert!(!set_max_sessions(tx, "n1", U1, 257)?);
            assert!(set_max_sessions(tx, "n1", U1, 64)?);
            assert_eq!(steve_store::runtime::session_limit(tx, "n1")?, 64);
            assert!(set_state(tx, "n1", U1, "pending", "active")?);
            assert_eq!(get(tx, "n1")?.unwrap().max_sessions, 64);
            revoke(tx, "n1", U1, 4)?;
            assert!(!set_max_sessions(tx, "n1", U1, 32)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_nodes_own_choice_of_owner_context_overrides_the_hub_default() {
    let t = fresh();
    t.store
        .write::<_, StoreError>(|tx| {
            create_pairing(tx, "ctx", U1, 1, 1000)?;
            claim_pairing(tx, "ctx", &node("n1", &[6; 32], "ctx-fp"), 2)?;
            assert_eq!(get(tx, "n1")?.unwrap().owner_context, None);
            // nothing set anywhere: on, the harness's own behavior
            assert!(owner_context_default(tx)?);
            assert!(owner_context(tx, "n1")?);
            assert!(owner_context(tx, "unknown")?);
            set_owner_context_default(tx, false, 3)?;
            assert!(!owner_context(tx, "n1")?, "the Hub turned it off");
            assert!(!set_owner_context(tx, "n1", U2, Some(true))?, "not theirs");
            assert!(set_owner_context(tx, "n1", U1, Some(true))?);
            assert_eq!(get(tx, "n1")?.unwrap().owner_context, Some(true));
            assert!(owner_context(tx, "n1")?, "the Node's own choice wins");
            set_owner_context_default(tx, true, 4)?;
            assert!(set_owner_context(tx, "n1", U1, Some(false))?);
            assert!(
                !owner_context(tx, "n1")?,
                "off on this Node though on by default"
            );
            assert!(set_owner_context(tx, "n1", U1, None)?);
            assert!(owner_context(tx, "n1")?, "back to the Hub's default");
            revoke(tx, "n1", U1, 4)?;
            assert!(!set_owner_context(tx, "n1", U1, Some(false))?);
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
fn admin_node_operations_cover_all_owners_and_refuse_local_mutations() {
    let t = fresh();
    let s = &t.store;
    let k1 = [1u8; 32];
    let k2 = [2u8; 32];
    let k3 = [4u8; 32];
    let kl = [3u8; 32];
    s.write::<_, StoreError>(|tx| {
        steve_store::UserRows(tx).insert(U_ADMIN, "default", U_ADMIN, "Admin", "owner", 1)?;
        steve_store::UserRows(tx).insert(U_MEMBER, "default", U_MEMBER, "Member", "member", 2)?;
        assert!(steve_store::UserRows(tx).is_hub_admin(U_ADMIN)?);
        assert!(!steve_store::UserRows(tx).is_hub_admin(U_MEMBER)?);
        assert!(!steve_store::UserRows(tx).is_hub_admin("usr_0000000000000099")?);

        steve_store::node_directory::register_local(
            tx,
            &NewNode {
                node_id: "local",
                name: "Hub Host",
                pubkey: &kl,
                fingerprint: "fpl",
            },
            U_ADMIN,
            1,
        )?;
        create_pairing_as(tx, "ha", U_ADMIN, 10, 200, true)?;
        assert_eq!(
            claim_pairing(tx, "ha", &node("n_admin", &k1, "fp1"), 11)?.as_deref(),
            Some(U_ADMIN)
        );
        create_pairing_as(tx, "hm", U_MEMBER, 12, 200, true)?;
        assert_eq!(
            claim_pairing(tx, "hm", &node("n_mem", &k2, "fp2"), 13)?.as_deref(),
            Some(U_MEMBER)
        );
        create_pairing(tx, "hp", U_MEMBER, 14, 200)?;
        assert_eq!(
            claim_pairing(tx, "hp", &node("n_pending", &k3, "fp3"), 15)?.as_deref(),
            Some(U_MEMBER)
        );
        Ok(())
    })
    .unwrap();

    let listed: Vec<String> = s
        .read(|r| list_all(r))
        .unwrap()
        .into_iter()
        .map(|n| n.node_id)
        .collect();
    assert_eq!(listed, vec!["local", "n_admin", "n_mem", "n_pending"]);

    s.write::<_, StoreError>(|tx| {
        assert!(!revoke(tx, "local", U_ADMIN, 20)?);
        assert_eq!(
            set_state_admin(tx, "local", "active", "paused")?,
            AdminNodeMutation::LocalNotSupported
        );
        assert_eq!(
            revoke_admin(tx, "local", U_ADMIN, 20)?,
            AdminNodeMutation::LocalNotSupported
        );
        assert_eq!(
            set_state_admin(tx, "n_missing", "active", "paused")?,
            AdminNodeMutation::NotFound
        );
        assert_eq!(
            revoke_admin(tx, "n_missing", U_ADMIN, 20)?,
            AdminNodeMutation::NotFound
        );
        assert_eq!(
            set_state_admin(tx, "n_pending", "active", "paused")?,
            AdminNodeMutation::InvalidState {
                current: "pending".into()
            }
        );

        let AdminNodeMutation::Applied(paused) = set_state_admin(tx, "n_mem", "active", "paused")?
        else {
            panic!("expected pause to apply");
        };
        assert_eq!(paused.owner, U_MEMBER);
        let AdminNodeMutation::Applied(resumed) = set_state_admin(tx, "n_mem", "paused", "active")?
        else {
            panic!("expected resume to apply");
        };
        assert_eq!(resumed.owner, U_MEMBER);
        let AdminNodeMutation::Applied(revoked) = revoke_admin(tx, "n_mem", U_ADMIN, 30)? else {
            panic!("expected revoke to apply");
        };
        assert_eq!(revoked.owner, U_MEMBER);
        assert_eq!(
            revoke_admin(tx, "n_mem", U_ADMIN, 31)?,
            AdminNodeMutation::AlreadyRevoked
        );
        let row = get(tx, "n_mem")?.unwrap();
        assert_eq!(row.state, "revoked");
        assert_eq!(row.owner, U_MEMBER);
        assert_eq!(row.revoked_by.as_deref(), Some(U_ADMIN));

        // Latest pause reason distinguishes takeover_suspected from subsequent manual pause.
        audit(
            tx,
            Some("n_admin"),
            None,
            "takeover_suspected",
            Some("dup"),
            40,
        )?;
        assert!(latest_pause_is_takeover(tx, "n_admin")?);
        audit(
            tx,
            Some("n_admin"),
            Some(U_ADMIN),
            "admin_resume",
            Some(U_ADMIN),
            41,
        )?;
        assert!(!latest_pause_is_takeover(tx, "n_admin")?);
        audit(
            tx,
            Some("n_admin"),
            Some(U_ADMIN),
            "admin_pause",
            Some(U_ADMIN),
            42,
        )?;
        assert!(!latest_pause_is_takeover(tx, "n_admin")?);
        Ok(())
    })
    .unwrap();
}

#[test]
fn takeover_notice_closes_on_resume_or_revoke_not_rotate() {
    use serde_json::json;
    use steve_store::notify::{NoticeCause, NoticeClass, post_coded_in};
    use steve_store::thread::list_notices;
    use steve_store::{WS, node_directory};

    let t = fresh();
    let s = &t.store;

    let keys = [
        ("n1", [1u8; 32], "fp1"),
        ("n2", [2u8; 32], "fp2"),
        ("n3", [3u8; 32], "fp3"),
        ("n4", [4u8; 32], "fp4"),
        ("n5", [5u8; 32], "fp5"),
    ];
    s.write::<_, StoreError>(|tx| {
        for (id, pk, fp) in keys {
            let code_hash = format!("h_{id}");
            create_pairing(tx, &code_hash, U1, 1, 1000)?;
            claim_pairing(tx, &code_hash, &node(id, &pk, fp), 2)?;
            assert!(set_state(tx, id, U1, "pending", "active")?);
            assert!(set_state(tx, id, U1, "active", "paused")?);
            post_coded_in(
                tx,
                WS,
                "system",
                NoticeClass::itemless_fail(NoticeCause::NodeTakeoverSuspected { node_id: id }),
                &format!("takeover {id}"),
                "hub.node.takeover_suspected",
                &json!({"name": id}),
            )?;
        }
        Ok(())
    })
    .unwrap();

    // Bare reconnect / admit_link while paused must NOT close takeover notices (takeovers ARE reconnects).
    s.write::<_, StoreError>(|tx| {
        assert!(node_directory::admit_link(tx, "n1", "direct", 5)?.is_some());
        Ok(())
    })
    .unwrap();

    let closed_by_for = |node_id: &str| -> (bool, Option<String>) {
        let target_text = format!("takeover {node_id}");
        let row = s
            .read(|r| list_notices(r, WS, 20))
            .unwrap()
            .into_iter()
            .find(|n| n.text == target_text)
            .unwrap();
        (row.closed_at.is_some(), row.closed_by)
    };
    for id in ["n1", "n2", "n3", "n4", "n5"] {
        assert_eq!(closed_by_for(id), (false, None));
    }

    // 1. Key rotation leaves n1 paused, so its takeover notice must stay open until resumed.
    s.write::<_, StoreError>(|tx| {
        assert!(node_directory::rotate_key(
            tx,
            "n1",
            &[1u8; 32],
            &[11u8; 32],
            "fp1_new"
        )?);
        Ok(())
    })
    .unwrap();
    for id in ["n1", "n2", "n3", "n4", "n5"] {
        assert_eq!(closed_by_for(id), (false, None));
    }

    // 1b. Owner resume closes n1's notice (while n2..n5 remain open).
    s.write::<_, StoreError>(|tx| {
        assert!(set_state(tx, "n1", U1, "paused", "active")?);
        Ok(())
    })
    .unwrap();
    assert_eq!(closed_by_for("n1"), (true, Some("recovered".into())));
    for id in ["n2", "n3", "n4", "n5"] {
        assert_eq!(closed_by_for(id), (false, None));
    }

    // 2. Owner resume closes n2's notice as well.
    s.write::<_, StoreError>(|tx| {
        assert!(set_state(tx, "n2", U1, "paused", "active")?);
        Ok(())
    })
    .unwrap();
    assert_eq!(closed_by_for("n2"), (true, Some("recovered".into())));
    for id in ["n3", "n4", "n5"] {
        assert_eq!(closed_by_for(id), (false, None));
    }

    // 3. Owner revoke closes n3's notice.
    s.write::<_, StoreError>(|tx| {
        assert!(revoke(tx, "n3", U1, 20)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(closed_by_for("n3"), (true, Some("recovered".into())));
    assert_eq!(closed_by_for("n4"), (false, None));
    assert_eq!(closed_by_for("n5"), (false, None));

    // 4. Hub admin resume closes n4's notice.
    s.write::<_, StoreError>(|tx| {
        assert!(matches!(
            set_state_admin(tx, "n4", "paused", "active")?,
            AdminNodeMutation::Applied(_)
        ));
        Ok(())
    })
    .unwrap();
    assert_eq!(closed_by_for("n4"), (true, Some("recovered".into())));
    assert_eq!(closed_by_for("n5"), (false, None));

    // 5. Hub admin revoke closes n5's notice.
    s.write::<_, StoreError>(|tx| {
        assert!(matches!(
            revoke_admin(tx, "n5", U_ADMIN, 20)?,
            AdminNodeMutation::Applied(_)
        ));
        Ok(())
    })
    .unwrap();
    assert_eq!(closed_by_for("n5"), (true, Some("recovered".into())));
}
