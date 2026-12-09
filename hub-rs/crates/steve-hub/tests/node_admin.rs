//! B4: Hub administrator API for listing all paired Nodes across members, pausing/resuming/revoking
//! any remote Node with actor+owner audit logs and owner-scoped `DevicesEvent::Node` events, and
//! unifying Hub-admin checks on `users.role = 'owner'` across every admin endpoint.

mod node_harness;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use node_harness::{Hub, dial, dial_url_as};
use serde_json::{Value, json};
use steve_node_api::NodeId;
use steve_node_api::testkit::FakeNode;
use steve_node_wire::Identity;
use steve_runtime::testkit::eventually_sync;
use steve_store::testkit::hub::node_checks;
use steve_store::{BusEvent, FnPublisher, Store, UserRows};
use steve_types::DomainEvent;
use tower::ServiceExt;

const ADMIN1: &str = "usr_00000000000000a1";
const ADMIN2: &str = "usr_00000000000000a2";
const MEMBER: &str = "usr_00000000000000b1";
const OTHER: &str = "usr_00000000000000b2";
const MEMBER2: &str = "usr_00000000000000b3";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn post_in_ws(h: &Hub, user: &str, ws: &str, path: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{}{path}", h.url()))
        .header("x-test-user", user)
        .header("x-test-ws", ws)
        .json(&body)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

async fn watched() -> (Hub, Arc<Mutex<Vec<BusEvent>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let dir = tempfile::tempdir().unwrap();
    let keep = seen.clone();
    let store = Store::open(
        dir.path().join("steve.sqlite3"),
        FnPublisher(move |e| keep.lock().unwrap().push(e)),
    )
    .unwrap();
    store.ensure_workspace().unwrap();
    (Hub::on(dir, store, None).await, seen)
}

async fn get(h: &Hub, user: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .get(format!("{}{path}", h.url()))
        .header("x-test-user", user)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

fn seed_user(store: &Store, id: &str, name: &str, user_role: &str, created: i64) {
    store
        .write(|w| {
            UserRows(w).insert(id, "default", id, name, user_role, created)?;
            steve_store::Members::new(w).add("default", id, "owner", created)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

fn register_local_node(store: &Store, owner: &str) -> Identity {
    let id = Identity::generate().unwrap();
    let pubkey = id.public();
    let fp = steve_node_wire::identity::fingerprint(&pubkey);
    store
        .write(|w| {
            steve_store::node_directory::register_local(
                w,
                &steve_store::nodes::NewNode {
                    node_id: "local",
                    name: "Hub Host Mini",
                    pubkey: &pubkey,
                    fingerprint: &fp,
                },
                owner,
                1,
            )
        })
        .unwrap();
    id
}

fn audit_entries(store: &Store, reader: &str, action_filter: &str) -> steve_store::AuditPage {
    let page = store.audit_page("default", reader, None, 100).unwrap();
    let entries = page
        .entries
        .into_iter()
        .filter(|e| e.action == action_filter)
        .collect();
    steve_store::AuditPage {
        entries,
        names: page.names,
        more: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_hub_admin_gets_403_even_if_workspace_owner_while_own_nodes_still_work() {
    let h = Hub::start().await;
    seed_user(&h.store, ADMIN1, "Lin Zhou", "owner", 1);
    let (_member_id, member_node) = h.paired(MEMBER).await;
    // Member owns workspace `default` (`workspace_members.role = 'owner'`) but is NOT Hub admin.
    h.store
        .write(|w| UserRows(w).set_role(MEMBER, "member"))
        .unwrap();
    seed_user(&h.store, OTHER, "Wang Lei", "member", 20);
    let (_other_id, other_node) = h.paired(OTHER).await;
    h.store
        .write(|w| UserRows(w).set_role(OTHER, "member"))
        .unwrap();

    for (method, path) in [
        ("GET", "/api/admin/nodes".to_string()),
        ("POST", format!("/api/admin/nodes/{member_node}/pause")),
        ("POST", format!("/api/admin/nodes/{other_node}/pause")),
        ("POST", format!("/api/admin/nodes/{other_node}/resume")),
        ("POST", format!("/api/admin/nodes/{other_node}/revoke")),
        ("POST", format!("/api/admin/nodes/{other_node}/fly")),
    ] {
        let (status, body) = if method == "GET" {
            get(&h, MEMBER, &path).await
        } else {
            h.post(MEMBER, &path, json!({})).await
        };
        assert_eq!(status, 403, "{method} {path} must forbid member: {body}");
        assert_eq!(body["reason"], "node.admin_only", "{body}");
    }

    // Member's own `/api/nodes` list + pause/resume continue to work normally; other user's node stays 409.
    let (s, mine) = get(&h, MEMBER, "/api/nodes").await;
    assert_eq!(s, 200);
    let nodes = mine["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["node_id"], member_node.as_str());
    assert_eq!(
        h.post(
            MEMBER,
            &format!("/api/nodes/{member_node}/pause"),
            json!({})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        h.post(
            MEMBER,
            &format!("/api/nodes/{member_node}/resume"),
            json!({})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        h.post(MEMBER, &format!("/api/nodes/{other_node}/pause"), json!({}))
            .await
            .0,
        409
    );

    assert_eq!(
        node_checks::node_state_by_node_id(&h.store, other_node.as_str()).unwrap(),
        "active"
    );
    assert_eq!(
        audit_entries(&h.store, ADMIN1, "node.pause").entries.len(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_can_list_pause_resume_revoke_member_node_with_audit_and_owner_events() {
    let (h, seen) = watched().await;
    seed_user(&h.store, ADMIN1, "Lin Zhou", "owner", 1);
    let _local_id = register_local_node(&h.store, ADMIN1);
    let (_admin_id, admin_node) = h.paired(ADMIN1).await;

    seed_user(&h.store, MEMBER, "Wang Lei", "member", 10);
    let (member_id, member_node) = h.paired(MEMBER).await;

    let rt = h.fleet.start(&member_node).unwrap();
    let fake = FakeNode::new(member_node.as_str());
    let link = dial(&h, &member_id, &member_node, fake.clone(), 1)
        .await
        .unwrap();
    eventually_sync("member node linked", || {
        h.svc.registry.current(member_node.as_str()).is_some()
    })
    .await;

    // 1. GET /api/admin/nodes returns built-in local (owner_kind = hub even when DB owner is ADMIN1),
    // admin's own, and member's node without exposing fingerprint or raw owner_role.
    let (s, list_body) = get(&h, ADMIN1, "/api/admin/nodes").await;
    assert_eq!(s, 200, "{list_body}");
    let list = list_body["nodes"].as_array().unwrap();
    assert_eq!(
        list.len(),
        3,
        "expected local + admin + member nodes: {list_body}"
    );

    let local_row = list.iter().find(|n| n["node_id"] == "local").unwrap();
    assert_eq!(local_row["local"], true);
    assert_eq!(local_row["owner_kind"], "hub");
    assert!(local_row["owner_name"].is_null(), "{local_row}");
    assert_eq!(local_row["owner_is_hub_admin"], false);
    assert_eq!(local_row["is_mine"], false);
    assert!(local_row.get("fingerprint").is_none());
    assert!(local_row.get("owner_role").is_none());

    let admin_row = list
        .iter()
        .find(|n| n["node_id"] == admin_node.as_str())
        .unwrap();
    assert_eq!(admin_row["owner_kind"], "user");
    assert_eq!(admin_row["owner"], ADMIN1);
    assert_eq!(admin_row["owner_is_hub_admin"], true);
    assert_eq!(admin_row["is_mine"], true);
    assert!(admin_row.get("fingerprint").is_none());
    assert!(admin_row.get("owner_role").is_none());

    let member_row = list
        .iter()
        .find(|n| n["node_id"] == member_node.as_str())
        .unwrap();
    assert_eq!(member_row["owner_kind"], "user");
    assert_eq!(member_row["owner"], MEMBER);
    assert_eq!(member_row["owner_name"], "Wang Lei");
    assert_eq!(member_row["owner_is_hub_admin"], false);
    assert_eq!(member_row["is_mine"], false);
    assert_eq!(member_row["state"], "active");
    assert_eq!(member_row["linked"], true);
    assert!(member_row.get("offline").is_none());
    assert!(member_row.get("last_seen").is_some());

    // 2. Built-in local node uses devices.status for admission (persisting across register_local
    // replay) and rejects admin pause/resume/revoke and owner revoke with 409.
    h.store
        .devices()
        .upsert(&steve_store::DeviceInfo {
            id: "hub".into(),
            name: "Hub Host Mini".into(),
            ..Default::default()
        })
        .unwrap();
    h.store
        .devices()
        .patch(
            "hub",
            &steve_store::DevicePatch {
                status: Some("paused".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let _ = register_local_node(&h.store, ADMIN1);
    let (s, paused_list) = get(&h, ADMIN1, "/api/admin/nodes").await;
    assert_eq!(s, 200);
    let local_paused = paused_list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == "local")
        .unwrap();
    assert_eq!(local_paused["state"], "paused");
    h.store
        .devices()
        .patch(
            "hub",
            &steve_store::DevicePatch {
                status: Some("online".into()),
                ..Default::default()
            },
        )
        .unwrap();

    for action in ["pause", "resume", "revoke"] {
        let (s, body) = h
            .post(
                ADMIN1,
                &format!("/api/admin/nodes/local/{action}"),
                json!({}),
            )
            .await;
        assert_eq!(s, 409, "local {action} must return 409: {body}");
        assert_eq!(
            body["reason"], "node.admin_local_managed_separately",
            "{body}"
        );
    }
    let (s, body) = h.post(ADMIN1, "/api/nodes/local/revoke", json!({})).await;
    assert_eq!(s, 409, "owner revoke of local must return 409: {body}");

    // 3. Unknown node ID -> 404 (not 409); unknown action -> 404.
    let (s, body) = h
        .post(
            ADMIN1,
            "/api/admin/nodes/node_does_not_exist/pause",
            json!({}),
        )
        .await;
    assert_eq!(s, 404, "{body}");
    assert_eq!(body["reason"], "node.admin_node_not_found", "{body}");
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/fly"),
            json!({}),
        )
        .await;
    assert_eq!(s, 404, "{body}");
    assert_eq!(body["reason"], "node.admin_action_not_found", "{body}");

    // Clear prior handshake events before testing admin actions.
    seen.lock().unwrap().clear();

    // 4. Admin pauses member's node -> DB paused, manual pause_reason, runtime held, node_audit + default WS audit.
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/pause"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        node_checks::node_state_by_node_id(&h.store, member_node.as_str()).unwrap(),
        "paused"
    );
    assert!(rt.is_holding());
    assert_eq!(
        steve_store::testkit::hub::node_audit_count(
            &h.store,
            member_node.as_str(),
            ADMIN1,
            "admin_pause",
        )
        .unwrap(),
        1
    );
    let (s, after_pause) = get(&h, ADMIN1, "/api/admin/nodes").await;
    assert_eq!(s, 200);
    let paused_member = after_pause["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == member_node.as_str())
        .unwrap();
    assert_eq!(paused_member["pause_reason"], "manual");
    eventually_sync("pause event", || {
        seen.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BusEvent::Domain(DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user }))
                if id.as_str() == member_node.as_str() && user.as_str() == MEMBER
            )
        })
    })
    .await;

    // 5. Admin resumes member's node -> DB active, audit recorded.
    seen.lock().unwrap().clear();
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/resume"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        node_checks::node_state_by_node_id(&h.store, member_node.as_str()).unwrap(),
        "active"
    );
    eventually_sync("resume event", || {
        seen.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BusEvent::Domain(DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user }))
                if id.as_str() == member_node.as_str() && user.as_str() == MEMBER
            )
        })
    })
    .await;

    // 6. Takeover-suspected auto-pause surfaces pause_reason=takeover_suspected; resume + manual pause clears it to manual.
    h.store
        .write(|tx| {
            assert!(
                steve_store::node_directory::pause_after_takeover(tx, admin_node.as_str())?
                    .is_some()
            );
            steve_store::nodes::audit(
                tx,
                Some(admin_node.as_str()),
                None,
                "takeover_suspected",
                Some("dup key"),
                now_ms(),
            )
        })
        .unwrap();
    let (s, takeover_list) = get(&h, ADMIN1, "/api/admin/nodes").await;
    assert_eq!(s, 200);
    let takeover_row = takeover_list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == admin_node.as_str())
        .unwrap();
    assert_eq!(takeover_row["state"], "paused");
    assert_eq!(takeover_row["pause_reason"], "takeover_suspected");

    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{admin_node}/resume"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{admin_node}/pause"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    let (s, manual_list) = get(&h, ADMIN1, "/api/admin/nodes").await;
    assert_eq!(s, 200);
    let manual_row = manual_list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == admin_node.as_str())
        .unwrap();
    assert_eq!(manual_row["state"], "paused");
    assert_eq!(manual_row["pause_reason"], "manual");

    // 7. Admin revokes member's node -> DB revoked + revoked_by = ADMIN1, link closed, offline reason=revoked, future dial denied.
    seen.lock().unwrap().clear();
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/revoke"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    let (code, _) = tokio::time::timeout(Duration::from_secs(2), link.conn.closed())
        .await
        .expect("revoked live node closed");
    assert_eq!(code, steve_node_wire::close::DENIED);
    assert_eq!(
        dial(&h, &member_id, &member_node, fake, 2)
            .await
            .err()
            .unwrap()
            .code,
        "denied"
    );
    let revoked_row = h
        .store
        .read(|r| steve_store::nodes::get(r, member_node.as_str()))
        .unwrap()
        .unwrap();
    assert_eq!(revoked_row.state, "revoked");
    assert_eq!(revoked_row.owner, MEMBER);
    assert_eq!(revoked_row.revoked_by.as_deref(), Some(ADMIN1));
    assert!(revoked_row.revoked_at.is_some());
    // Repeating action on already revoked node returns 409 AdminAlreadyRevoked.
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/revoke"),
            json!({}),
        )
        .await;
    assert_eq!(s, 409, "{body}");
    assert_eq!(body["reason"], "node.admin_already_revoked", "{body}");
    eventually_sync("revoke event", || {
        seen.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BusEvent::Domain(DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user }))
                if id.as_str() == member_node.as_str() && user.as_str() == MEMBER
            )
        })
    })
    .await;

    // Verify audit trail records actor, owner, node_name, admin_action, and NAME_OF resolves usr_<16 hex> IDs.
    for action in ["node.pause", "node.resume", "node.revoke"] {
        let page = audit_entries(&h.store, ADMIN1, action);
        let entries: Vec<_> = page
            .entries
            .iter()
            .filter(|e| e.target == member_node.as_str())
            .collect();
        assert_eq!(entries.len(), 1, "missing audit row for {action}");
        let entry = entries[0];
        assert_eq!(entry.actor, ADMIN1);
        assert_eq!(entry.target, member_node.as_str());
        assert_eq!(entry.detail["actor"], ADMIN1);
        assert_eq!(entry.detail["owner"], MEMBER);
        assert_eq!(entry.detail["admin_action"], true);
        assert_eq!(entry.detail["on_behalf_of_other"], true);
        assert_eq!(page.names.get(ADMIN1).map(String::as_str), Some("Lin Zhou"));
        assert_eq!(page.names.get(MEMBER).map(String::as_str), Some("Wang Lei"));
    }

    // Verify GET /api/admin/nodes after revoke exposes revoked_by / revoked_by_name and offline reason.
    let (s, after_list) = get(&h, ADMIN1, "/api/admin/nodes").await;
    assert_eq!(s, 200);
    let rev = after_list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == member_node.as_str())
        .unwrap();
    assert_eq!(rev["state"], "revoked");
    assert_eq!(rev["revoked_by"], ADMIN1);
    assert!(rev["revoked_by_name"].as_str().is_some());
    assert_eq!(rev["offline"]["reason"], "revoked");

    // 8. Concurrently demoted admin is refused (403) inside write transaction.
    let (_m2_id, m2_node) = h.paired(MEMBER2).await;
    h.store
        .write(|w| {
            UserRows(w).set_role(MEMBER2, "member")?;
            UserRows(w).set_role(ADMIN1, "member")?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert_eq!(
        h.post(
            ADMIN1,
            &format!("/api/admin/nodes/{m2_node}/pause"),
            json!({})
        )
        .await
        .0,
        403
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_node_and_hub_admin_in_non_default_workspace_audit_scope() {
    let h = Hub::start().await;
    seed_user(&h.store, ADMIN1, "Lin Zhou", "owner", 1);
    // ADMIN2 is Hub admin (users.role = 'owner') but only a regular member in non-default ws_2.
    h.store
        .write(|w| {
            steve_store::Workspaces(w).insert("ws_2", "Team 2", 5)?;
            UserRows(w).insert(ADMIN2, "ws_2", ADMIN2, "Su Yan", "owner", 5)?;
            steve_store::Members::new(w).add("ws_2", ADMIN2, "member", 5)?;
            UserRows(w).insert(MEMBER, "default", MEMBER, "Wang Lei", "member", 6)?;
            steve_store::Members::new(w).add("default", MEMBER, "owner", 6)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Pending node: pause and resume -> 409 AdminStateConflict; revoke -> 200.
    let pending_id = Identity::generate().unwrap().public();
    let pending_fp = steve_node_wire::identity::fingerprint(&pending_id);
    let pending_node = NodeId::new("node_pending_1").unwrap();
    h.store
        .write(|tx| {
            steve_store::nodes::create_pairing(tx, "hash_pending_1", MEMBER, 1, 9_999_999_999_999)?;
            let claimed = steve_store::nodes::claim_pairing(
                tx,
                "hash_pending_1",
                &steve_store::nodes::NewNode {
                    node_id: pending_node.as_str(),
                    name: "Pending Box",
                    pubkey: &pending_id,
                    fingerprint: &pending_fp,
                },
                2,
            )?;
            assert_eq!(claimed.as_deref(), Some(MEMBER));
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    for action in ["pause", "resume"] {
        let (s, body) = h
            .post(
                ADMIN2,
                &format!("/api/admin/nodes/{pending_node}/{action}"),
                json!({}),
            )
            .await;
        assert_eq!(s, 409, "pending {action} must be 409: {body}");
        assert_eq!(body["reason"], "node.admin_state_conflict", "{body}");
    }
    let (s, body) = h
        .post(
            ADMIN2,
            &format!("/api/admin/nodes/{pending_node}/revoke"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "pending revoke must succeed: {body}");

    // Paired active node paused by ADMIN2 while viewing ws_2:
    // - node_audit row recorded directly
    // - workspace audit written to steve_store::WS ("default"), 0 rows in ws_2
    // - audit page.names resolves both ADMIN2 and OTHER via NAME_OF (without USER_NAME_OF)
    seed_user(&h.store, OTHER, "Chen Mo", "member", 10);
    let (_other_id, other_node) = h.paired(OTHER).await;
    h.store
        .write(|w| UserRows(w).set_role(OTHER, "member"))
        .unwrap();

    let (s, body) = post_in_ws(
        &h,
        ADMIN2,
        "ws_2",
        &format!("/api/admin/nodes/{other_node}/pause"),
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{body}");

    assert_eq!(
        steve_store::testkit::hub::node_audit_count(
            &h.store,
            other_node.as_str(),
            ADMIN2,
            "admin_pause",
        )
        .unwrap(),
        1
    );
    let ws2_audit = h.store.audit_page("ws_2", ADMIN2, None, 100).unwrap();
    assert!(
        !ws2_audit.entries.iter().any(|e| e.action == "node.pause"),
        "admin action from ws_2 must not write into ws_2: {:?}",
        ws2_audit.entries
    );
    let hub_ws_audit = audit_entries(&h.store, ADMIN2, "node.pause");
    assert_eq!(hub_ws_audit.entries.len(), 1);
    assert_eq!(hub_ws_audit.entries[0].actor, ADMIN2);
    assert_eq!(
        hub_ws_audit.names.get(ADMIN2).map(String::as_str),
        Some("Su Yan")
    );
    assert_eq!(
        hub_ws_audit.names.get(OTHER).map(String::as_str),
        Some("Chen Mo")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiple_hub_admins_both_see_local_node_and_admin_endpoints() {
    let h = Hub::start().await;
    seed_user(&h.store, ADMIN1, "First Admin", "owner", 1);
    seed_user(&h.store, ADMIN2, "Second Admin", "owner", 20);
    let local_id = register_local_node(&h.store, ADMIN1);
    let fake_local = FakeNode::new("local");
    let local_node = NodeId::new("local").unwrap();
    let _link = dial(&h, &local_id, &local_node, fake_local, 1)
        .await
        .unwrap();
    eventually_sync("local linked", || h.svc.registry.current("local").is_some()).await;

    // Both Hub admins see `local` in `/api/nodes` AND `/api/admin/nodes` (no first_owner gating).
    for admin in [ADMIN1, ADMIN2] {
        let (s, mine) = get(&h, admin, "/api/nodes").await;
        assert_eq!(s, 200);
        assert!(
            mine["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["node_id"] == "local"),
            "{admin} must see built-in Hub Node in /api/nodes: {mine}"
        );
        let (s, all) = get(&h, admin, "/api/admin/nodes").await;
        assert_eq!(s, 200);
        assert!(
            all["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["node_id"] == "local"),
            "{admin} must see built-in Hub Node in /api/admin/nodes: {all}"
        );
    }

    // Second Hub admin can also exercise local file-access recheck and put_default (previously restricted to first_owner / access().owner()).
    let (s, fa) = h
        .post(ADMIN2, "/api/nodes/local/file-access", json!({}))
        .await;
    assert_eq!(
        s, 200,
        "second Hub admin must recheck local file-access: {fa}"
    );
    let put_res = reqwest::Client::new()
        .put(format!("{}/api/nodes/upgrade-default", h.url()))
        .header("x-test-user", ADMIN2)
        .json(&json!({ "policy": "auto" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_res.status().as_u16(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_router_rejects_non_admin_with_403_and_allows_admin_empty_list() {
    async fn ctx_mw(mut req: Request, next: Next) -> Response {
        let role = req
            .headers()
            .get("x-test-role")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("member")
            .to_string();
        let mut user = serde_json::Map::new();
        user.insert("id".into(), json!(ADMIN1));
        user.insert("role".into(), json!(role));
        req.extensions_mut().insert(steve_hub::api::Ctx {
            user,
            me: ADMIN1.into(),
            ws: "default".into(),
            client: None,
        });
        next.run(req).await
    }

    let app = Router::new()
        .nest("/api", steve_hub::nodes::off_router())
        .layer(middleware::from_fn(ctx_mw));

    let member_req = Request::builder()
        .uri("/api/admin/nodes")
        .header("x-test-role", "member")
        .body(Body::empty())
        .unwrap();
    let member_resp = app.clone().oneshot(member_req).await.unwrap();
    assert_eq!(member_resp.status().as_u16(), 403);

    let member_post = Request::builder()
        .method("POST")
        .uri("/api/admin/nodes/local/pause")
        .header("x-test-role", "member")
        .body(Body::empty())
        .unwrap();
    let member_post_resp = app.clone().oneshot(member_post).await.unwrap();
    assert_eq!(member_post_resp.status().as_u16(), 403);
    let member_post_bytes = axum::body::to_bytes(member_post_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let member_post_json: Value = serde_json::from_slice(&member_post_bytes).unwrap();
    assert_eq!(member_post_json["reason"], "node.admin_only");

    let admin_req = Request::builder()
        .uri("/api/admin/nodes")
        .header("x-test-role", "owner")
        .body(Body::empty())
        .unwrap();
    let admin_resp = app.clone().oneshot(admin_req).await.unwrap();
    assert_eq!(admin_resp.status().as_u16(), 200);

    let admin_post = Request::builder()
        .method("POST")
        .uri("/api/admin/nodes/local/pause")
        .header("x-test-role", "owner")
        .body(Body::empty())
        .unwrap();
    let admin_post_resp = app.oneshot(admin_post).await.unwrap();
    assert_eq!(admin_post_resp.status().as_u16(), 409);
    let admin_post_bytes = axum::body::to_bytes(admin_post_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let admin_post_json: Value = serde_json::from_slice(&admin_post_bytes).unwrap();
    assert_eq!(admin_post_json["reason"], "node.admin_nodes_off");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_resume_keeps_upgrade_only_link_runtime_paused() {
    use steve_node_wire::RemoteSink;

    let h = Hub::start().await;
    // Keep ADMIN1 outside `default` so MEMBER remains the sole workspace member when binding the remote Node.
    h.store
        .write(|w| {
            steve_store::Workspaces(w).insert("ws_admin", "Admin Workspace", 1)?;
            UserRows(w).insert(ADMIN1, "ws_admin", ADMIN1, "Lin Zhou", "owner", 1)?;
            steve_store::Members::new(w).add("ws_admin", ADMIN1, "owner", 1)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let (member_id, member_node) = h.paired(MEMBER).await;
    h.store
        .write(|w| UserRows(w).set_role(MEMBER, "member"))
        .unwrap();

    let fake = FakeNode::new(member_node.as_str());
    let first = dial(&h, &member_id, &member_node, fake.clone(), 1)
        .await
        .unwrap();
    fake.connect(Arc::new(RemoteSink(first.link.clone())));
    h.session("s_upgrade_pause");
    let rt = h.bind(&member_node, "s_upgrade_pause");
    eventually_sync("session reconciled and ready", || {
        node_checks::binding_phase_by_session(&h.store, "s_upgrade_pause").unwrap() == "ready"
    })
    .await;

    // Hub admin pauses the member's Node while it is on a normal link.
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/pause"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    eventually_sync("runtime paused after admin pause", || rt.is_paused()).await;

    // Detach the normal link and reconnect with a future/incompatible protocol -> upgrade-only link.
    first
        .conn
        .close(None, steve_node_wire::close::GOODBYE, "replacing release");
    eventually_sync("first link detached", || {
        h.svc.registry.current(member_node.as_str()).is_none()
    })
    .await;
    let incompatible = dial_url_as(
        &h.ws_url(),
        &h.svc.hub_id,
        &member_id,
        &member_node,
        fake.clone(),
        1,
        steve_node_api::PROTOCOL + 1,
    )
    .await
    .unwrap();
    eventually_sync("upgrade link attached", || {
        h.fleet.remote(&member_node).is_upgrade()
    })
    .await;
    assert!(rt.is_paused());

    // Admin resumes the Node in DB while the link is still upgrade-only:
    // DB becomes `active`, but the runtime stays paused until a compatible link attaches.
    let (s, body) = h
        .post(
            ADMIN1,
            &format!("/api/admin/nodes/{member_node}/resume"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    let row = h
        .store
        .read(|r| steve_store::nodes::get(r, member_node.as_str()))
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "active");
    assert!(
        rt.is_paused(),
        "admin resume must keep an upgrade-only runtime paused"
    );

    rt.prompt("s_upgrade_pause", "queued while upgrade-only", "user", &[])
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // While held by `paused`, turns stay waiting and no `start_turn` command is planned yet.
    assert!(node_checks::command_state_by_method(&h.store, "start_turn").is_err());
    assert!(!fake.log().iter().any(|(method, _)| *method == "start_turn"));

    // Once a compatible protocol link connects, the runtime pause clears and dispatches the queued turn.
    incompatible
        .conn
        .close(None, steve_node_wire::close::GOODBYE, "upgraded");
    eventually_sync("upgrade link detached", || {
        h.svc.registry.current(member_node.as_str()).is_none()
    })
    .await;
    let restored = dial(&h, &member_id, &member_node, fake.clone(), 1)
        .await
        .unwrap();
    fake.connect(Arc::new(RemoteSink(restored.link.clone())));
    eventually_sync("compatible link clears pause and dispatches turn", || {
        !rt.is_paused() && fake.log().iter().any(|(method, _)| *method == "start_turn")
    })
    .await;
}
