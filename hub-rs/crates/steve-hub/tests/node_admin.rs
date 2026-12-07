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
use node_harness::{Hub, dial};
use serde_json::{Value, json};
use steve_node_api::NodeId;
use steve_node_api::testkit::FakeNode;
use steve_node_wire::Identity;
use steve_runtime::testkit::eventually_sync;
use steve_store::testkit::hub::node_checks;
use steve_store::{BusEvent, FnPublisher, Store, UserRows};
use steve_types::DomainEvent;
use tower::ServiceExt;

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
    seed_user(&h.store, "usr_admin", "Lin Zhou", "owner", 1);
    let (_member_id, member_node) = h.paired("usr_member").await;
    // Member owns workspace `default` (`workspace_members.role = 'owner'`) but is NOT Hub admin.
    h.store
        .write(|w| UserRows(w).set_role("usr_member", "member"))
        .unwrap();
    seed_user(&h.store, "usr_other", "Wang Lei", "member", 20);
    let (_other_id, other_node) = h.paired("usr_other").await;
    h.store
        .write(|w| UserRows(w).set_role("usr_other", "member"))
        .unwrap();

    for (method, path) in [
        ("GET", "/api/admin/nodes".to_string()),
        ("POST", format!("/api/admin/nodes/{member_node}/pause")),
        ("POST", format!("/api/admin/nodes/{other_node}/pause")),
        ("POST", format!("/api/admin/nodes/{other_node}/resume")),
        ("POST", format!("/api/admin/nodes/{other_node}/revoke")),
    ] {
        let (status, body) = if method == "GET" {
            get(&h, "usr_member", &path).await
        } else {
            h.post("usr_member", &path, json!({})).await
        };
        assert_eq!(status, 403, "{method} {path} must forbid member: {body}");
    }

    // Member's own `/api/nodes` list + pause/resume continue to work normally; other user's node stays 409.
    let (s, mine) = get(&h, "usr_member", "/api/nodes").await;
    assert_eq!(s, 200);
    let nodes = mine["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["node_id"], member_node.as_str());
    assert_eq!(
        h.post(
            "usr_member",
            &format!("/api/nodes/{member_node}/pause"),
            json!({})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        h.post(
            "usr_member",
            &format!("/api/nodes/{member_node}/resume"),
            json!({})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        h.post(
            "usr_member",
            &format!("/api/nodes/{other_node}/pause"),
            json!({})
        )
        .await
        .0,
        409
    );

    assert_eq!(
        node_checks::node_state_by_node_id(&h.store, other_node.as_str()).unwrap(),
        "active"
    );
    assert!(
        audit_entries(&h.store, "usr_admin", "node.pause")
            .entries
            .len()
            == 0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_can_list_pause_resume_revoke_member_node_with_audit_and_owner_events() {
    let (h, seen) = watched().await;
    seed_user(&h.store, "usr_admin", "Lin Zhou", "owner", 1);
    let _local_id = register_local_node(&h.store, "system");
    let (_admin_id, admin_node) = h.paired("usr_admin").await;

    seed_user(&h.store, "usr_member", "Wang Lei", "member", 10);
    let (member_id, member_node) = h.paired("usr_member").await;

    let rt = h.fleet.start(&member_node).unwrap();
    let fake = FakeNode::new(member_node.as_str());
    let link = dial(&h, &member_id, &member_node, fake.clone(), 1)
        .await
        .unwrap();
    eventually_sync("member node linked", || {
        h.svc.registry.current(member_node.as_str()).is_some()
    })
    .await;

    // 1. GET /api/admin/nodes returns built-in local + admin's own + member's node with owner metadata.
    let (s, list_body) = get(&h, "usr_admin", "/api/admin/nodes").await;
    assert_eq!(s, 200, "{list_body}");
    let list = list_body["nodes"].as_array().unwrap();
    assert_eq!(
        list.len(),
        3,
        "expected local + admin + member nodes: {list_body}"
    );

    let local_row = list.iter().find(|n| n["node_id"] == "local").unwrap();
    assert_eq!(local_row["local"], true);

    let admin_row = list
        .iter()
        .find(|n| n["node_id"] == admin_node.as_str())
        .unwrap();
    assert_eq!(admin_row["owner"], "usr_admin");
    assert_eq!(admin_row["is_mine"], true);

    let member_row = list
        .iter()
        .find(|n| n["node_id"] == member_node.as_str())
        .unwrap();
    assert_eq!(member_row["owner"], "usr_member");
    assert_eq!(member_row["owner_name"], "Wang Lei");
    assert_eq!(member_row["owner_role"], "member");
    assert_eq!(member_row["is_mine"], false);
    assert_eq!(member_row["state"], "active");
    assert_eq!(member_row["linked"], true);
    assert!(member_row.get("last_seen").is_some());

    // 2. Built-in local node cannot be revoked by admin (409), while pause/resume succeed.
    let (s, body) = h
        .post("usr_admin", "/api/admin/nodes/local/revoke", json!({}))
        .await;
    assert_eq!(s, 409, "local node revoke must be refused: {body}");

    // Clear prior handshake events before testing admin actions.
    seen.lock().unwrap().clear();

    // 3. Admin pauses member's node -> DB paused, runtime held, owner DevicesEvent::Node, audit + node_audit.
    let (s, body) = h
        .post(
            "usr_admin",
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
    eventually_sync("pause owner event", || {
        seen.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BusEvent::Domain(DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user }))
                if id.as_str() == member_node.as_str() && user.as_str() == "usr_member"
            )
        })
    })
    .await;

    // 4. Admin resumes member's node -> DB active, audit recorded.
    seen.lock().unwrap().clear();
    let (s, body) = h
        .post(
            "usr_admin",
            &format!("/api/admin/nodes/{member_node}/resume"),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        node_checks::node_state_by_node_id(&h.store, member_node.as_str()).unwrap(),
        "active"
    );
    eventually_sync("resume owner event", || {
        seen.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BusEvent::Domain(DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user }))
                if id.as_str() == member_node.as_str() && user.as_str() == "usr_member"
            )
        })
    })
    .await;

    // 5. Admin revokes member's node -> DB revoked + revoked_by = usr_admin, link closed, future dial denied, owner untouched.
    seen.lock().unwrap().clear();
    let (s, body) = h
        .post(
            "usr_admin",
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
    assert_eq!(revoked_row.owner, "usr_member");
    assert_eq!(revoked_row.revoked_by.as_deref(), Some("usr_admin"));
    assert!(revoked_row.revoked_at.is_some());
    eventually_sync("revoke owner event", || {
        seen.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BusEvent::Domain(DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user }))
                if id.as_str() == member_node.as_str() && user.as_str() == "usr_member"
            )
        })
    })
    .await;

    // Verify audit trail records actor, owner, node_name, admin_action, and name lookup works.
    for action in ["node.pause", "node.resume", "node.revoke"] {
        let page = audit_entries(&h.store, "usr_admin", action);
        assert_eq!(page.entries.len(), 1, "missing audit row for {action}");
        let entry = &page.entries[0];
        assert_eq!(entry.actor, "usr_admin");
        assert_eq!(entry.target, member_node.as_str());
        assert_eq!(entry.detail["actor"], "usr_admin");
        assert_eq!(entry.detail["owner"], "usr_member");
        assert_eq!(entry.detail["admin_action"], true);
        assert_eq!(entry.detail["on_behalf_of_other"], true);
        assert_eq!(
            page.names.get("usr_admin").map(String::as_str),
            Some("Lin Zhou")
        );
        assert_eq!(
            page.names.get("usr_member").map(String::as_str),
            Some("Wang Lei")
        );
    }

    // Verify GET /api/admin/nodes after revoke exposes revoked_by / revoked_by_name.
    let (s, after_list) = get(&h, "usr_admin", "/api/admin/nodes").await;
    assert_eq!(s, 200);
    let rev = after_list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == member_node.as_str())
        .unwrap();
    assert_eq!(rev["state"], "revoked");
    assert_eq!(rev["revoked_by"], "usr_admin");
    assert!(rev["revoked_by_name"].as_str().is_some());

    // 6. Concurrently demoted admin is refused (403) inside write transaction.
    let (_m2_id, m2_node) = h.paired("usr_m2").await;
    h.store
        .write(|w| {
            UserRows(w).set_role("usr_m2", "member")?;
            UserRows(w).set_role("usr_admin", "member")?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert_eq!(
        h.post(
            "usr_admin",
            &format!("/api/admin/nodes/{m2_node}/pause"),
            json!({})
        )
        .await
        .0,
        403
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiple_hub_admins_both_see_local_node_and_admin_endpoints() {
    let h = Hub::start().await;
    seed_user(&h.store, "usr_owner_1", "First Admin", "owner", 1);
    seed_user(&h.store, "usr_owner_2", "Second Admin", "owner", 20);
    let local_id = register_local_node(&h.store, "system");
    let fake_local = FakeNode::new("local");
    let local_node = NodeId::new("local").unwrap();
    let _link = dial(&h, &local_id, &local_node, fake_local, 1)
        .await
        .unwrap();
    eventually_sync("local linked", || h.svc.registry.current("local").is_some()).await;

    // Both Hub admins see `local` in `/api/nodes` AND `/api/admin/nodes` (no first_owner gating).
    for admin in ["usr_owner_1", "usr_owner_2"] {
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
        .post("usr_owner_2", "/api/nodes/local/file-access", json!({}))
        .await;
    assert_eq!(
        s, 200,
        "second Hub admin must recheck local file-access: {fa}"
    );
    let put_res = reqwest::Client::new()
        .put(format!("{}/api/nodes/upgrade-default", h.url()))
        .header("x-test-user", "usr_owner_2")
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
        user.insert("id".into(), json!("u1"));
        user.insert("role".into(), json!(role));
        req.extensions_mut().insert(steve_hub::api::Ctx {
            user,
            me: "u1".into(),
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

    let admin_req = Request::builder()
        .uri("/api/admin/nodes")
        .header("x-test-role", "owner")
        .body(Body::empty())
        .unwrap();
    let admin_resp = app.oneshot(admin_req).await.unwrap();
    assert_eq!(admin_resp.status().as_u16(), 200);
}
