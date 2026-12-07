//! The actual Hub wiring, session-authenticated MCP endpoint and `channel.v2` connector provider.
//! No direct calls to Channels or synthetic registry entries: discovery/pins/calls use public routes.

use super::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use steve_channel_api::{
    CapabilityGapReason, CapabilityKey, ChannelError, ChannelErrorCode, ErrorScope, ProfileDecl,
    RetryDirective,
};
use steve_channel_wire::{DEFAULT_TEST_WS_TOKEN as TOKEN, WsChannelServer};
use steve_channels::connector::tool_name;
use steve_channels::fake::v2::{CapabilityProfile, FakeChannelDriver};

async fn rpc(e: &Env, token: &str, body: Value) -> Value {
    let r = e
        .http
        .post(format!("{}/mcp", e.base))
        .bearer_auth(token)
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .expect("MCP request");
    let status = r.status();
    let text = r.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    serde_json::from_str(&text).expect("MCP JSON")
}

async fn call(e: &Env, name: &str, arguments: Value) -> Value {
    rpc(
        e,
        "connector-session-token",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":name,"arguments":arguments}}),
    )
    .await
}

fn answer(v: &Value) -> Value {
    assert_ne!(v["result"]["isError"], true, "{v}");
    serde_json::from_str(v["result"]["content"][0]["text"].as_str().expect("text"))
        .expect("connector answer JSON")
}

async fn catalog(e: &Env) -> Vec<Value> {
    rpc(
        e,
        "connector-session-token",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await["result"]["tools"]
        .as_array()
        .expect("catalog")
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_pins_and_dispatch_use_current_session_account_and_references() {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_capabilities(CapabilityProfile::MinimalTextOnly.capabilities());
    fake.set_plugin_id("fixture");
    fake.declare_extra_profile(ProfileDecl {
        id: "workspace_ops.v1".into(),
        spec_version: 1,
        capabilities: Vec::new(),
    });
    let op_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let write_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let lose_response = Arc::new(AtomicBool::new(false));
    {
        let op_calls = op_calls.clone();
        let write_calls = write_calls.clone();
        let lose_response = lose_response.clone();
        fake.set_profile_handler(
            move |req| match (req.profile.as_str(), req.method.as_str()) {
                ("workspace_ops.v1", "ops.manifest") => Ok(json!({
                    "id": "fixture",
                    "operations": [
                        {
                            "name": "search",
                            "description": "Search original documents",
                            "capability": "search",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"query": {"type": "string"}},
                                "required": ["query"],
                                "additionalProperties": false
                            },
                            "annotations": {
                                "readOnlyHint": true,
                                "idempotentHint": true,
                                "steve": {"resources": ["document"]}
                            }
                        },
                        {
                            "name": "read",
                            "description": "Read original document",
                            "capability": "read",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"reference": {"type": "string"}},
                                "required": ["reference"],
                                "additionalProperties": false
                            },
                            "bindings": {"reference": "reference"},
                            "annotations": {
                                "readOnlyHint": true,
                                "steve": {"resources": ["document"]}
                            }
                        },
                        {
                            "name": "update",
                            "description": "Update original document as you",
                            "capability": "write",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "reference": {"type": "string"},
                                    "text": {"type": "string"}
                                },
                                "required": ["reference", "text"],
                                "additionalProperties": false
                            },
                            "bindings": {"reference": "reference"},
                            "annotations": {
                                "readOnlyHint": false,
                                "destructiveHint": true,
                                "steve": {"resources": ["document"], "asYou": true}
                            }
                        }
                    ]
                })),
                ("workspace_ops.v1", "ops.call") => {
                    let args: Value = serde_json::to_value(&req.arguments).unwrap_or(Value::Null);
                    let name = args["name"].as_str().unwrap_or("");
                    op_calls.lock().unwrap().push(args.clone());
                    if name == "update" {
                        write_calls.lock().unwrap().push(args.clone());
                    }
                    if lose_response.load(Ordering::SeqCst) {
                        return Err(ChannelError::simple(
                            ChannelErrorCode::NetworkTimeout,
                            RetryDirective::Never,
                            ErrorScope::Operation,
                        ));
                    }
                    match name {
                        "search" => Ok(json!({"references": [{
                            "kind": "reference",
                            "external_id": "document-7",
                            "original_type": "document",
                            "title": "Design"
                        }]})),
                        "read" => Ok(json!({"content": [{"type": "text", "text": "original"}]})),
                        _ => Ok(json!({"ok": true})),
                    }
                }
                _ => Err(ChannelError::invalid_field("method", "unknown")),
            },
        );
    }
    let server = WsChannelServer::start(TOKEN, fake.clone()).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, connection) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({
                "adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}
            })),
        )
        .await;
    assert_eq!(status, 200, "{connection}");
    let conn = connection["id"].as_str().unwrap();
    let me = store_fixture::default_workspace_member(&e.db).unwrap();
    let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        b"connector-session-token",
    ));
    store_fixture::seed_connector_session(&e.db, &me, &hash).unwrap();
    let search = tool_name(conn, "search");
    let read = tool_name(conn, "read");
    let update = tool_name(conn, "update");
    assert!(!catalog(&e).await.iter().any(|t| t["name"] == search));
    let discovered = answer(
        &call(
            &e,
            "steve_tools_search",
            json!({"source":"connector","resource":"document","kind":"read"}),
        )
        .await,
    );
    let tools = discovered["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "{discovered}");
    let found = tools.iter().find(|t| t["name"] == search).unwrap();
    assert_eq!(
        found["annotations"]["steve"]["source"],
        format!("connector:fixture/{conn}")
    );
    assert_eq!(found["annotations"]["idempotentHint"], true);
    assert!(
        op_calls.lock().unwrap().is_empty(),
        "discovery never executes operations"
    );
    assert_eq!(fake.history_call_count(), 0);
    let writes = answer(
        &call(
            &e,
            "steve_tools_search",
            json!({"source":format!("connector:fixture/{conn}"),"kind":"write"}),
        )
        .await,
    );
    assert_eq!(writes["tools"][0]["name"], update);
    assert_eq!(writes["tools"][0]["annotations"]["steve"]["asYou"], true);
    let pin = format!("/api/bots/steve/tool-pins/tool/{search}");
    assert_eq!(e.call("PUT", &pin, None).await.0, 200);
    assert!(catalog(&e).await.iter().any(|t| t["name"] == search));
    assert_eq!(e.call("DELETE", &pin, None).await.0, 200);
    assert!(!catalog(&e).await.iter().any(|t| t["name"] == search));
    let bad = call(
        &e,
        "steve_tool_call",
        json!({"name":search,"arguments":{"query":"Design","account":"forged"}}),
    )
    .await;
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    assert!(op_calls.lock().unwrap().is_empty());
    let result = answer(
        &call(
            &e,
            "steve_tool_call",
            json!({"name":search,"arguments":{"query":"Design"}}),
        )
        .await,
    );
    let reference = result["references"][0]["reference_id"].as_str().unwrap();
    assert!(reference.starts_with("ref_"));
    let n: i64 = store_fixture::connector_reference_count(&e.db).unwrap();
    assert_eq!(n, 1, "real Store boot applied migration 070");
    let n: i64 = store_fixture::channel_message_count(&e.db).unwrap();
    assert_eq!(n, 0, "search does not import history");
    let bad = call(
        &e,
        "steve_tool_call",
        json!({"name":read,"arguments":{"reference":"document-7"}}),
    )
    .await;
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    let result = answer(
        &call(
            &e,
            "steve_tool_call",
            json!({"name":read,"arguments":{"reference":reference}}),
        )
        .await,
    );
    assert_eq!(result["content"][0]["text"], "original");
    assert_eq!(
        op_calls.lock().unwrap().last().unwrap()["arguments"]["reference"],
        "document-7"
    );
    lose_response.store(true, Ordering::SeqCst);
    let unknown = answer(
        &call(
            &e,
            "steve_tool_call",
            json!({"name":update,"arguments":{"reference":reference,"text":"change"}}),
        )
        .await,
    );
    assert_eq!(unknown["status"], "unknown");
    assert_eq!(unknown["retry"], false);
    assert_eq!(write_calls.lock().unwrap().len(), 1);
    let calls = op_calls.lock().unwrap().len();
    // Existing source-reply MCP now commits an intent and a real C6 draft atomically. No model
    // backend or outbound platform is required to exercise identity and durable submission.
    store_fixture::seed_connector_output_source(&e.db, conn).unwrap();
    let first = answer(
        &call(
            &e,
            "steve_reply_source",
            json!({"text":"Progress recorded","key":"wired-output"}),
        )
        .await,
    );
    assert_eq!(first["status"], "draft");
    let again = answer(
        &call(
            &e,
            "steve_reply_source",
            json!({"text":"Progress recorded","key":"wired-output"}),
        )
        .await,
    );
    assert_eq!(first["id"], again["id"]);
    let delivery = e
        .call(
            "GET",
            &format!("/api/deliveries/{}", first["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(delivery.0, 200);
    assert_eq!(delivery.1["message_id"], first["message_id"]);
    let intent = json!({
        "key":"wired-output", "identity":"as_you",
        "content":{"markdown":"Progress recorded"},
        "source_message_id":"output-source",
        "reason":"item:connector-item", "urgency":"normal"
    });
    let submitted = e
        .call("POST", "/api/deliveries", Some(intent.clone()))
        .await;
    assert_eq!(submitted.0, 200, "{submitted:?}");
    assert_eq!(submitted.1["id"], first["id"]);
    let mut changed = intent;
    changed["content"]["markdown"] = json!("A different update");
    assert_eq!(
        e.call("POST", "/api/deliveries", Some(changed)).await.0,
        409
    );
    let n: i64 = store_fixture::output_delivery_count(&e.db).unwrap();
    assert_eq!(n, 1);
    store_fixture::expire_connector_refs(&e.db).unwrap();
    assert_eq!(
        call(
            &e,
            "steve_tool_call",
            json!({"name":read,"arguments":{"reference":reference}})
        )
        .await["result"]["isError"],
        true
    );
    assert_eq!(op_calls.lock().unwrap().len(), calls);
    // Capability removal and pause are checked even with an existing pin/known name/reference.
    let path = format!("/api/connections/{conn}");
    assert_eq!(
        e.call("PATCH", &path, Some(json!({"caps":["msg.receive"]})))
            .await
            .0,
        200
    );
    let writes = answer(
        &call(
            &e,
            "steve_tools_search",
            json!({"source":"connector","kind":"write"}),
        )
        .await,
    );
    assert!(writes["tools"].as_array().unwrap().is_empty());
    assert_eq!(
        call(
            &e,
            "steve_tool_call",
            json!({"name":update,"arguments":{"reference":reference,"text":"again"}})
        )
        .await["result"]["isError"],
        true
    );
    assert_eq!(
        e.call("PATCH", &path, Some(json!({"paused":true}))).await.0,
        200
    );
    assert_eq!(
        call(
            &e,
            "steve_tool_call",
            json!({"name":search,"arguments":{"query":"Design"}})
        )
        .await["result"]["isError"],
        true
    );
    assert_eq!(
        e.call("PATCH", &path, Some(json!({"paused":false})))
            .await
            .0,
        200
    );
    // The recorded requester wins over an owner audit; never borrow the owner identity.
    store_fixture::seed_connector_user(&e.db).unwrap();
    store_fixture::seed_connector_membership(&e.db).unwrap();
    store_fixture::set_connector_requester(&e.db, Some("connector-other")).unwrap();
    let hidden = answer(&call(&e, "steve_tools_search", json!({"source":"connector"})).await);
    assert!(hidden["tools"].as_array().unwrap().is_empty(), "{hidden}");
    assert_eq!(
        call(
            &e,
            "steve_tool_call",
            json!({"name":search,"arguments":{"query":"Design"}})
        )
        .await["result"]["isError"],
        true
    );
    // A Node-bound session keeps its own principal even if the item later names the owner.
    store_fixture::set_connector_requester(&e.db, Some(&me)).unwrap();
    for principal in ["connector-other", "svc:default"] {
        store_fixture::bind_connector_principal(&e.db, principal).unwrap();
        let hidden = answer(&call(&e, "steve_tools_search", json!({"source":"connector"})).await);
        assert!(
            hidden["tools"].as_array().unwrap().is_empty(),
            "{principal}: {hidden}"
        );
        assert_eq!(
            call(
                &e,
                "steve_tool_call",
                json!({"name":search,"arguments":{"query":"Design"}})
            )
            .await["result"]["isError"],
            true,
            "{principal} must not borrow the item's new requester"
        );
        let denied = call(
            &e,
            "steve_reply_source",
            json!({"text":"Must not borrow owner access","key":format!("denied-{principal}")}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true, "{principal}: {denied}");
        let n: i64 = store_fixture::output_delivery_count(&e.db).unwrap();
        assert_eq!(n, 1);
        store_fixture::unbind_connector_principal(&e.db).unwrap();
    }
    // Service work with an owner audit must not acquire the owner's connector either.
    store_fixture::set_connector_requester(&e.db, None).unwrap();
    let hidden = answer(&call(&e, "steve_tools_search", json!({"source":"connector"})).await);
    assert!(hidden["tools"].as_array().unwrap().is_empty());
    assert_eq!(
        call(
            &e,
            "steve_tool_call",
            json!({"name":search,"arguments":{"query":"Design"}})
        )
        .await["result"]["isError"],
        true
    );
    store_fixture::set_connector_session_item(&e.db, None).unwrap();
    let hidden = answer(&call(&e, "steve_tools_search", json!({"source":"connector"})).await);
    assert!(hidden["tools"].as_array().unwrap().is_empty());
    // Conversely, a recorded personal principal is usable only while still a member.
    store_fixture::bind_connector_principal(&e.db, &me).unwrap();
    let visible = answer(&call(&e, "steve_tools_search", json!({"source":"connector"})).await);
    assert_eq!(visible["tools"].as_array().unwrap().len(), 2);
    store_fixture::remove_connector_membership(&e.db, &me).unwrap();
    let hidden = answer(&call(&e, "steve_tools_search", json!({"source":"connector"})).await);
    assert!(hidden["tools"].as_array().unwrap().is_empty());
    assert_eq!(
        call(
            &e,
            "steve_tool_call",
            json!({"name":search,"arguments":{"query":"Design"}})
        )
        .await["result"]["isError"],
        true
    );
    store_fixture::set_connector_session_item(&e.db, Some("connector-item")).unwrap();
    let denied = call(
        &e,
        "steve_reply_source",
        json!({"text":"Departed requester","key":"departed"}),
    )
    .await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    let n: i64 = store_fixture::output_delivery_count(&e.db).unwrap();
    assert_eq!(n, 1);
    assert_eq!(op_calls.lock().unwrap().len(), calls);
    assert_eq!(fake.history_call_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connector_declaring_calendar_v1_is_a_calendar_source() {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let mut non_im_caps = CapabilityProfile::MinimalTextOnly.capabilities();
    non_im_caps.history = steve_channel_api::CapabilityState::unavailable(
        steve_channel_api::CapabilityGapReason::PlatformUnsupported,
    );
    fake.set_capabilities(non_im_caps);
    fake.set_plugin_id("calfix");
    fake.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["cal.read".into(), "instances".into()],
    });
    let now = steve_store::now();
    fake.set_profile_handler(
        move |req| match (req.profile.as_str(), req.method.as_str()) {
            ("calendar.v1", "cal.calendars.list") => {
                Ok(json!({"calendars": [{"id": "primary", "name": "Team", "role": "owner"}]}))
            }
            ("calendar.v1", "cal.events.list") => Ok(json!({
                "events": [{
                    "id": "e1",
                    "title": "Plan",
                    "start": {"ms": now + 3_600_000},
                    "end": {"ms": now + 5_400_000}
                }]
            })),
            _ => Err(ChannelError::invalid_field("method", "unknown")),
        },
    );
    let server = WsChannelServer::start(TOKEN, fake.clone()).await.unwrap();
    let e = start_with(&[("STEVE_CALENDAR_DEMO", "1".into())]).await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, connection) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(status, 200, "{connection}");
    let conn = connection["id"].as_str().unwrap();
    let (s, v) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["calendars"][0]["name"], "Team");
    assert_eq!(v["features"], json!(["instances"]));
    let (s, v) = e
        .call(
            "GET",
            &format!("/api/calendar/events?from={}&to={}", now, now + 86_400_000),
            None,
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["events"][0]["title"], "Plan", "{v}");
    let methods: Vec<String> = fake
        .profile_calls()
        .into_iter()
        .filter(|p| p.profile == "calendar.v1")
        .map(|p| p.method)
        .collect();
    assert_eq!(methods, ["cal.calendars.list", "cal.events.list"]);
    assert!(
        fake.profile_calls()
            .into_iter()
            .all(|p| p.profile != "workspace_ops.v1")
    );
    // the built-in sources are on the 接入 page (the demo only because it was asked for)
    let (_, x) = e.call("GET", "/api/connections/integrations", None).await;
    let providers: Vec<&str> = x["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert!(
        providers.contains(&"ics") && providers.contains(&"cal_demo"),
        "{providers:?}"
    );
    let domains: Vec<&str> = x["domains"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert_eq!(
        domains,
        [
            "im",
            "calendar",
            "docs",
            "directory",
            "mail",
            "repo",
            "tasks"
        ]
    );
    let ext_conn = x["providers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["connections"].as_array().into_iter().flatten())
        .find(|c| c["id"] == conn)
        .expect("connector connection in integrations");
    let areas: Vec<&str> = ext_conn["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["area"].as_str())
        .collect();
    assert_eq!(
        areas,
        ["calendar"],
        "calendar-only connector must project into calendar only: {ext_conn}"
    );
    assert_eq!(ext_conn["plugin_id"], "calfix");
    let linked_cal = ext_conn["linked"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["domain"] == "calendar")
        .expect("linked calendar summary");
    assert_eq!(linked_cal["count"], 1);
    assert_eq!(linked_cal["active"], 1);
    assert_eq!(linked_cal["href"], "#/calendar");
    assert_eq!(
        ext_conn["available_caps"],
        json!(["msg.receive", "cal.read"])
    );
    assert_eq!(ext_conn["capabilities"][0]["state"], "on");

    // Turning cal.read off via PATCH stops calendar sync and flips the area to off while
    // keeping msg.receive available for the ext_ws changes feed.
    let (s, patched) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"caps": ["msg.receive"]})),
        )
        .await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(patched["caps"], json!(["msg.receive"]));
    let (_, x_off) = e.call("GET", "/api/connections/integrations", None).await;
    let ext_off = x_off["providers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["connections"].as_array().into_iter().flatten())
        .find(|c| c["id"] == conn)
        .expect("connector connection after disable");
    assert_eq!(ext_off["capabilities"][0]["state"], "off");
    assert_eq!(
        ext_off["available_caps"],
        json!(["msg.receive", "cal.read"])
    );
    let (s, sync_off) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 404, "{sync_off}");

    // Turning cal.read back on restores the capability and re-enables sync.
    let (s, patched_on) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"caps": ["msg.receive", "cal.read"]})),
        )
        .await;
    assert_eq!(s, 200, "{patched_on}");
    assert_eq!(patched_on["caps"], json!(["msg.receive", "cal.read"]));
    let (s, sync_on) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{sync_on}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_023_calendar_connector_upgrades_with_calendar_enabled_and_respects_opt_out() {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let mut non_im_caps = CapabilityProfile::MinimalTextOnly.capabilities();
    non_im_caps.history = steve_channel_api::CapabilityState::unavailable(
        steve_channel_api::CapabilityGapReason::PlatformUnsupported,
    );
    fake.set_capabilities(non_im_caps);
    fake.set_plugin_id("calfix");
    fake.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["cal.read".into(), "instances".into()],
    });
    let now = steve_store::now();
    fake.set_profile_handler(
        move |req| match (req.profile.as_str(), req.method.as_str()) {
            ("calendar.v1", "cal.calendars.list") => {
                Ok(json!({"calendars":[{"id":"primary","name":"Feishu Primary","role":"owner"}]}))
            }
            ("calendar.v1", "cal.events.list") => Ok(json!({
                "events":[{"id":"ev_1","title":"Standup","start":{"ms":now + 3_600_000},"end":{"ms":now + 5_400_000}}]
            })),
            _ => Err(ChannelError::invalid_field("method", "unknown")),
        },
    );
    let server = WsChannelServer::start(TOKEN, fake.clone()).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let conn = created["id"].as_str().unwrap().to_string();

    // Rewind the stored row to exact v0.22 production shape: caps still carry stale
    // `msg.send_as_user`, lack `cal.read`, and `disabled_caps` is empty (owner never opted out).
    store_fixture::set_connection_caps_raw(&e.db, &conn, &["msg.receive", "msg.send_as_user"], &[])
        .unwrap();

    // 1. Read paths immediately converge caps to a subset of available_caps with cal.read ON.
    let (s, one) = e
        .call("GET", &format!("/api/connections/{conn}"), None)
        .await;
    assert_eq!(s, 200, "{one}");
    assert_eq!(one["caps"], json!(["msg.receive", "cal.read"]));
    assert_eq!(one["available_caps"], json!(["msg.receive", "cal.read"]));

    let (s, ig) = e.call("GET", "/api/connections/integrations", None).await;
    assert_eq!(s, 200, "{ig}");
    let ext_conn = ig["providers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["connections"].as_array().into_iter().flatten())
        .find(|c| c["id"] == conn.as_str())
        .expect("calendar connector in integrations");
    assert_eq!(ext_conn["caps"], json!(["msg.receive", "cal.read"]));
    assert_eq!(
        ext_conn["available_caps"],
        json!(["msg.receive", "cal.read"])
    );
    assert_eq!(ext_conn["capabilities"][0]["area"], "calendar");
    assert_eq!(ext_conn["capabilities"][0]["state"], "on");

    // GET /api/calendar/sources returns the upgraded connection and sync works.
    let (s, sources) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(s, 200, "{sources}");
    let source_ids: Vec<&str> = sources
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["connection_id"].as_str())
        .collect();
    assert_eq!(source_ids, vec![conn.as_str()], "{sources}");
    let (s, synced) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{synced}");
    assert_eq!(synced["calendars"][0]["name"], "Feishu Primary");

    // 2. Write convergence via update_config (hello metadata update) persists converged caps in DB.
    e.seams
        .channels
        .connections()
        .update_config("default", &conn, |cfg| {
            cfg["connector"]["profiles"][0]["features"] = json!(["instances", "changes"]);
            true
        })
        .await;
    assert_eq!(
        store_fixture::connection_caps_raw(&e.db, &conn).unwrap(),
        (
            vec!["msg.receive".to_string(), "cal.read".to_string()],
            Vec::<String>::new(),
        )
    );

    // 3. Explicit owner opt-out turns calendar OFF and persists across config updates,
    //    pause/resume, and credential reconnects.
    let (s, patched_off) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"caps": ["msg.receive"]})),
        )
        .await;
    assert_eq!(s, 200, "{patched_off}");
    assert_eq!(patched_off["caps"], json!(["msg.receive"]));
    assert_eq!(
        store_fixture::connection_caps_raw(&e.db, &conn).unwrap(),
        (
            vec!["msg.receive".to_string()],
            vec!["cal.read".to_string()],
        )
    );
    let (s, sources_off) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(s, 200, "{sources_off}");
    assert_eq!(sources_off, json!([]));

    // Simulated hello metadata refresh must NOT re-enable owner-disabled cal.read.
    e.seams
        .channels
        .connections()
        .update_config("default", &conn, |cfg| {
            cfg["connector"]["profiles"][0]["features"] = json!(["instances"]);
            true
        })
        .await;
    // Pause and resume must NOT re-enable cal.read.
    assert_eq!(
        e.call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"paused": true})),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        e.call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"paused": false})),
        )
        .await
        .0,
        200
    );
    // Reconnecting the same account without explicit caps must NOT re-enable cal.read.
    let (s, reconnected) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(s, 200, "{reconnected}");
    assert_eq!(reconnected["id"], conn);
    let (s, still_off) = e
        .call("GET", &format!("/api/connections/{conn}"), None)
        .await;
    assert_eq!(s, 200, "{still_off}");
    assert_eq!(still_off["caps"], json!(["msg.receive"]));
    assert_eq!(
        e.call("GET", "/api/calendar/sources", None).await,
        (200, json!([]))
    );

    // 4. Turning calendar back ON clears disabled_caps and restores sync.
    let (s, back_on) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"caps": ["msg.receive", "cal.read"]})),
        )
        .await;
    assert_eq!(s, 200, "{back_on}");
    assert_eq!(back_on["caps"], json!(["msg.receive", "cal.read"]));
    assert_eq!(
        store_fixture::connection_caps_raw(&e.db, &conn).unwrap(),
        (
            vec!["msg.receive".to_string(), "cal.read".to_string()],
            Vec::<String>::new(),
        )
    );
    let (s, sources_back) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(s, 200, "{sources_back}");
    assert_eq!(sources_back.as_array().unwrap().len(), 1);

    // 5. Turning ALL caps off and reconnecting must never resurrect disabled capabilities.
    let (s, all_off) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"caps": []})),
        )
        .await;
    assert_eq!(s, 200, "{all_off}");
    assert_eq!(all_off["caps"], json!([]));
    let (s, reconnected_off) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(s, 200, "{reconnected_off}");
    let (s, after_reconnect) = e
        .call("GET", &format!("/api/connections/{conn}"), None)
        .await;
    assert_eq!(s, 200, "{after_reconnect}");
    assert_eq!(after_reconnect["caps"], json!([]));
    assert_eq!(
        store_fixture::connection_caps_raw(&e.db, &conn).unwrap(),
        (
            Vec::<String>::new(),
            vec!["cal.read".to_string(), "msg.receive".to_string()],
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn calendar_v1_with_empty_profile_caps_defaults_to_cal_read_source() {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let mut non_im_caps = CapabilityProfile::MinimalTextOnly.capabilities();
    non_im_caps.history = steve_channel_api::CapabilityState::unavailable(
        steve_channel_api::CapabilityGapReason::PlatformUnsupported,
    );
    fake.set_capabilities(non_im_caps);
    fake.set_plugin_id("calfix");
    // `profile.caps: []` (only feature `"instances"` declared) defaults to `cal.read` across ExtWs,
    // migration 161, and ProfileSource.
    fake.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["instances".into()],
    });
    let now = steve_store::now();
    fake.set_profile_handler(
        move |req| match (req.profile.as_str(), req.method.as_str()) {
            ("calendar.v1", "cal.calendars.list") => {
                Ok(json!({"calendars":[{"id":"primary","name":"Implicit CalRead","role":"owner"}]}))
            }
            ("calendar.v1", "cal.events.list") => Ok(json!({
                "events":[{"id":"ev_imp","title":"Review","start":{"ms":now + 3_600_000},"end":{"ms":now + 5_400_000}}]
            })),
            _ => Err(ChannelError::invalid_field("method", "unknown")),
        },
    );
    let server = WsChannelServer::start(TOKEN, fake.clone()).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let conn = created["id"].as_str().unwrap();

    let (s, one) = e
        .call("GET", &format!("/api/connections/{conn}"), None)
        .await;
    assert_eq!(s, 200, "{one}");
    assert_eq!(one["caps"], json!(["msg.receive", "cal.read"]));
    assert_eq!(one["available_caps"], json!(["msg.receive", "cal.read"]));

    let (s, sources) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(s, 200, "{sources}");
    let source_ids: Vec<&str> = sources
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["connection_id"].as_str())
        .collect();
    assert_eq!(
        source_ids,
        vec![conn],
        "calendar.v1 with empty profile.caps must be exposed as a calendar source: {sources}"
    );

    let (s, synced) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{synced}");
    assert_eq!(synced["calendars"][0]["name"], "Implicit CalRead");
}

#[tokio::test(flavor = "multi_thread")]
async fn ext_ws_calendar_profile_preserves_missing_permission_unsupported_and_auth_errors() {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_plugin_id("calerr");
    fake.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["cal.read".into()],
    });
    let reply: Arc<Mutex<Result<Value, ChannelError>>> =
        Arc::new(Mutex::new(Err(ChannelError::capability_unsupported(
            CapabilityKey::Signals,
            CapabilityGapReason::MissingPermission {
                scope_code: "calendar.read".into(),
            },
        ))));
    let reply_h = reply.clone();
    fake.set_profile_handler(
        move |req| match (req.profile.as_str(), req.method.as_str()) {
            ("calendar.v1", "cal.calendars.list") => reply_h.lock().unwrap().clone(),
            ("calendar.v1", "cal.events.list") => Ok(json!({ "events": [] })),
            _ => Err(ChannelError::invalid_field("method", "unknown")),
        },
    );

    let server = WsChannelServer::start(TOKEN, fake.clone()).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let conn = created["id"].as_str().unwrap().to_string();

    // 1) CapabilityUnsupported(MissingPermission { scope_code: "calendar.read" })
    eventually(
        "ext_ws calendar discovery error surfaced on /api/calendar/sources",
        || {
            let e = &e;
            let conn = conn.clone();
            async move {
                let (s, sources) = e.call("GET", "/api/calendar/sources", None).await;
                s == 200
                    && sources
                        .as_array()
                        .and_then(|arr| arr.iter().find(|x| x["connection_id"] == conn))
                        .is_some_and(|x| {
                            x["last_error"]["kind"] == "missing_permission"
                                && x["last_error"]["scope"] == "calendar.read"
                        })
            }
        },
    )
    .await;

    // 2) PermissionDenied(MissingScope { scope_code })
    *reply.lock().unwrap() = Err(ChannelError::missing_permission(
        "calendar.calendar_list.readonly",
    ));
    let (s, synced) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{synced}");
    assert_eq!(
        synced["last_error"]["kind"], "missing_permission",
        "{synced}"
    );
    assert_eq!(
        synced["last_error"]["scope"], "calendar.calendar_list.readonly",
        "{synced}"
    );

    // 3) CapabilityUnsupported(PlatformUnsupported) -> unsupported (no scope)
    *reply.lock().unwrap() = Err(ChannelError::capability_unsupported(
        CapabilityKey::History,
        CapabilityGapReason::PlatformUnsupported,
    ));
    let (s, synced) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{synced}");
    assert_eq!(synced["last_error"]["kind"], "unsupported", "{synced}");
    assert!(synced["last_error"]["scope"].is_null(), "{synced}");

    // 4) Recovery clears last_error and discovers calendars
    *reply.lock().unwrap() =
        Ok(json!({"calendars": [{"id": "primary", "name": "Recovered", "role": "owner"}]}));
    let (s, synced) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{synced}");
    assert_eq!(synced["calendars"][0]["name"], "Recovered", "{synced}");
    assert!(synced["last_error"].is_null(), "{synced}");

    // 5) AuthRevoked -> SourceErrorKind::Auth + connection status="reauth"
    let fake_auth = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_auth.set_plugin_id("calauth");
    fake_auth.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["cal.read".into()],
    });
    fake_auth.set_profile_handler(
        move |req| match (req.profile.as_str(), req.method.as_str()) {
            ("calendar.v1", "cal.calendars.list") => Err(ChannelError::simple(
                ChannelErrorCode::AuthRevoked,
                RetryDirective::Never,
                ErrorScope::Connection,
            )),
            _ => Err(ChannelError::invalid_field("method", "unknown")),
        },
    );
    let server2 = WsChannelServer::start(TOKEN, fake_auth.clone())
        .await
        .unwrap();
    let e2 = start().await;
    assert_eq!(e2.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, created2) = e2
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server2.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(status, 200, "{created2}");
    let conn2 = created2["id"].as_str().unwrap().to_string();

    eventually(
        "ext_ws AuthRevoked marks reauth and records auth source error",
        || {
            let e2 = &e2;
            let conn2 = conn2.clone();
            async move {
                let (s, c) = e2
                    .call("GET", &format!("/api/connections/{conn2}"), None)
                    .await;
                s == 200
                    && c["status"] == "reauth"
                    && e2
                        .tools
                        .calendar
                        .last_source_error(&conn2)
                        .is_some_and(|err| err.kind == steve_calendar::SourceErrorKind::Auth)
            }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ext_ws_paused_connection_keeps_19_calendars_visible_without_rpc_and_wakes_on_resume() {
    use std::sync::atomic::AtomicUsize;

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_plugin_id("calpause");
    fake.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["cal.read".into()],
    });

    let profile_calls = Arc::new(AtomicUsize::new(0));
    let add_resumed_event = Arc::new(AtomicBool::new(false));
    let profile_calls_cb = profile_calls.clone();
    let add_resumed_cb = add_resumed_event.clone();

    let base_now = steve_store::now();
    let base_date = jiff::Timestamp::from_millisecond(base_now)
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    let query_from = base_date
        .yesterday()
        .unwrap()
        .yesterday()
        .unwrap()
        .to_string();
    let query_to = (0..5)
        .fold(base_date, |d, _| d.tomorrow().unwrap())
        .to_string();

    fake.set_profile_handler(move |req| {
        profile_calls_cb.fetch_add(1, Ordering::SeqCst);
        match (req.profile.as_str(), req.method.as_str()) {
            ("calendar.v1", "cal.calendars.list") => {
                let mut cals = Vec::with_capacity(19);
                for i in 0..19 {
                    let (role, name) = match i {
                        0 => ("owner", "Work".to_string()),
                        1 => ("owner", "Personal".to_string()),
                        2..=16 => ("reader", format!("Team Subscribed {}", i - 1)),
                        _ => ("free_busy", format!("Colleague Busy {}", i - 16)),
                    };
                    cals.push(json!({"id": format!("cal_{i}"), "name": name, "role": role}));
                }
                Ok(json!({"calendars": cals}))
            }
            ("calendar.v1", "cal.events.list") => {
                let args: Value = serde_json::to_value(&req.arguments).unwrap_or(Value::Null);
                let cal_id = args["calendar"].as_str().unwrap_or("");
                let mut evs = Vec::new();
                if cal_id == "cal_0" {
                    for i in 0..12 {
                        let start = base_now + (i + 1) * 1_800_000;
                        evs.push(json!({
                            "id": format!("ev_w_{i}"),
                            "title": format!("Plugin Meeting {i}"),
                            "start": {"ms": start},
                            "end": {"ms": start + 1_200_000},
                        }));
                    }
                    if add_resumed_cb.load(Ordering::SeqCst) {
                        let start = base_now + 36_000_000;
                        evs.push(json!({
                            "id": "ev_resumed_checkin",
                            "title": "Resumed check-in",
                            "start": {"ms": start},
                            "end": {"ms": start + 1_800_000},
                        }));
                    }
                } else if cal_id == "cal_2" {
                    for i in 0..12 {
                        let start = base_now + (i + 1) * 1_800_000 + 300_000;
                        evs.push(json!({
                            "id": format!("ev_s_{i}"),
                            "title": format!("Subscribed Briefing {i}"),
                            "start": {"ms": start},
                            "end": {"ms": start + 1_200_000},
                        }));
                    }
                }
                Ok(json!({"events": evs}))
            }
            _ => Err(ChannelError::invalid_field("method", "unknown")),
        }
    });

    let server = WsChannelServer::start(TOKEN, fake.clone()).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (status, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let conn = created["id"].as_str().unwrap().to_string();

    // Wait for background sync to cache all 19 calendars and 24 current-week events.
    let events_path = format!("/api/calendar/events?from={query_from}&to={query_to}");
    eventually(
        "ext_ws initial background sync populates 19 calendars and 24 events",
        || {
            let e = &e;
            let conn = conn.clone();
            let events_path = events_path.clone();
            async move {
                let (s, src) = e
                    .call("GET", &format!("/api/calendar/sources/{conn}"), None)
                    .await;
                let ready_cals = s == 200
                    && src["calendars"].as_array().is_some_and(|cals| {
                        cals.len() == 19 && cals.iter().all(|c| c["synced_at"].is_i64())
                    });
                if !ready_cals {
                    return false;
                }
                let (es, ag) = e.call("GET", &events_path, None).await;
                es == 200 && ag["events"].as_array().is_some_and(|xs| xs.len() >= 24)
            }
        },
    )
    .await;

    // Connect a separate IM-only ext_ws connection (distinct self_principal & workspace env)
    // to confirm paused IM-only connections still do NOT appear in /api/calendar/sources.
    let im_only = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    im_only.set_plugin_id("imonly");
    let im_server = WsChannelServer::start(TOKEN, im_only).await.unwrap();
    let e_im = start().await;
    assert_eq!(e_im.call("POST", "/api/vault/init", None).await.0, 200);
    let (st, im_created) = e_im
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":im_server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(st, 200, "{im_created}");
    let im_conn = im_created["id"].as_str().unwrap().to_string();
    assert_eq!(
        e_im.call(
            "PATCH",
            &format!("/api/connections/{im_conn}"),
            Some(json!({"paused": true})),
        )
        .await
        .0,
        200
    );
    assert_eq!(
        e_im.call("GET", "/api/calendar/sources", None).await,
        (200, json!([]))
    );
    assert_eq!(
        e_im.call("GET", &format!("/api/calendar/sources/{im_conn}"), None)
            .await
            .0,
        404
    );

    // Pause the 19-calendar connection and snapshot external RPC count.
    let (st, paused_conn) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"paused": true})),
        )
        .await;
    assert_eq!(st, 200, "{paused_conn}");
    assert_eq!(paused_conn["status"], "paused");
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let calls_while_paused = profile_calls.load(Ordering::SeqCst);

    // Paused connection stays visible on /api/calendar/sources* and /api/calendar/events, read-only.
    let (st, sources) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(st, 200, "{sources}");
    let src_entry = sources
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["connection_id"] == conn)
        .unwrap_or_else(|| panic!("paused source missing from {sources}"));
    assert_eq!(src_entry["status"], "paused");
    assert_eq!(src_entry["read_only"], true);
    assert!(src_entry["last_synced_at"].is_i64(), "{src_entry}");
    assert_eq!(src_entry["calendars"].as_array().unwrap().len(), 19);
    let sample_cal_id = src_entry["calendars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Work")
        .expect("Work calendar")["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (st, single) = e
        .call("GET", &format!("/api/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(st, 200, "{single}");
    assert_eq!(single["status"], "paused");
    assert_eq!(single["read_only"], true);
    assert_eq!(single["calendars"].as_array().unwrap().len(), 19);

    let (st, agenda) = e.call("GET", &events_path, None).await;
    assert_eq!(st, 200, "{agenda}");
    let event_titles: Vec<&str> = agenda["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["title"].as_str())
        .collect();
    assert!(event_titles.contains(&"Plugin Meeting 0"), "{agenda}");
    assert!(event_titles.contains(&"Subscribed Briefing 11"), "{agenda}");

    // Read-only enforcement while paused (POST /sync & PATCH calendar rejected 409).
    let (st, sync_err) = e
        .call("POST", &format!("/api/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(st, 409, "{sync_err}");
    assert_eq!(sync_err["reason"], "calendar.paused");

    let (st, patch_err) = e
        .call(
            "PATCH",
            &format!("/api/calendar/calendars/{sample_cal_id}"),
            Some(json!({"color": "#8b5cf6"})),
        )
        .await;
    assert_eq!(st, 409, "{patch_err}");
    assert_eq!(patch_err["reason"], "calendar.paused");

    assert_eq!(
        profile_calls.load(Ordering::SeqCst),
        calls_while_paused,
        "paused connection must make zero profile RPC calls"
    );

    // Resume connection -> background calendar.sync wakes immediately and pulls the new event.
    add_resumed_event.store(true, Ordering::SeqCst);
    let (st, resumed) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn}"),
            Some(json!({"paused": false})),
        )
        .await;
    assert_eq!(st, 200, "{resumed}");
    assert_eq!(resumed["status"], "ok");

    eventually("resumed ext_ws connection wakes calendar sync", || {
        let e = &e;
        let conn = conn.clone();
        let events_path = events_path.clone();
        let profile_calls = profile_calls.clone();
        async move {
            if profile_calls.load(Ordering::SeqCst) <= calls_while_paused {
                return false;
            }
            let (s, src) = e
                .call("GET", &format!("/api/calendar/sources/{conn}"), None)
                .await;
            if s != 200 || src["status"] != "ok" || src["read_only"] != false {
                return false;
            }
            let (es, ag) = e.call("GET", &events_path, None).await;
            es == 200
                && ag["events"]
                    .as_array()
                    .is_some_and(|xs| xs.iter().any(|x| x["title"] == "Resumed check-in"))
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_builtin_ics_and_demo_sources_keep_features_and_reject_writes_through_hub_wrappers()
{
    let e = start_with(&[("STEVE_CALENDAR_DEMO", "1".into())]).await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);

    // 1) Unsynced paused built-in ICS connection (wrapped in LocalizedCalendar<IcsSource>).
    let (st, created_ics) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter": "ics", "fields": {}})),
        )
        .await;
    assert_eq!(st, 200, "{created_ics}");
    let ics_conn = created_ics["id"].as_str().unwrap().to_string();

    let (st, paused_ics) = e
        .call(
            "PATCH",
            &format!("/api/connections/{ics_conn}"),
            Some(json!({"paused": true})),
        )
        .await;
    assert_eq!(st, 200, "{paused_ics}");
    assert_eq!(paused_ics["status"], "paused");

    let expected_ics_features = json!(["ical_uid", "instances"]);
    let (st, sources) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(st, 200, "{sources}");
    let ics_entry = sources
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["connection_id"] == ics_conn)
        .unwrap_or_else(|| panic!("paused unsynced ics source missing from {sources}"));
    assert_eq!(ics_entry["status"], "paused");
    assert_eq!(ics_entry["read_only"], true);
    assert!(ics_entry["last_synced_at"].is_null(), "{ics_entry}");
    assert_eq!(ics_entry["calendars"], json!([]));
    assert_eq!(ics_entry["features"], expected_ics_features);

    let (st, single_ics) = e
        .call("GET", &format!("/api/calendar/sources/{ics_conn}"), None)
        .await;
    assert_eq!(st, 200, "{single_ics}");
    assert_eq!(single_ics["status"], "paused");
    assert_eq!(single_ics["read_only"], true);
    assert_eq!(single_ics["features"], expected_ics_features);

    let (st, sync_err) = e
        .call(
            "POST",
            &format!("/api/calendar/sources/{ics_conn}/sync"),
            None,
        )
        .await;
    assert_eq!(st, 409, "{sync_err}");
    assert_eq!(sync_err["reason"], "calendar.paused");

    let empty_ics = "BEGIN:VCALENDAR\nVERSION:2.0\nEND:VCALENDAR\n";
    let (st, put_err) = e
        .call(
            "PUT",
            &format!("/api/calendar/sources/{ics_conn}/ics"),
            Some(json!({"name": "a.ics", "text": empty_ics})),
        )
        .await;
    assert_eq!(st, 409, "{put_err}");
    assert_eq!(put_err["reason"], "calendar.paused");

    // 2) Resume, upload a real ICS file so a cached calendar exists, then pause again.
    let (st, resumed_ics) = e
        .call(
            "PATCH",
            &format!("/api/connections/{ics_conn}"),
            Some(json!({"paused": false})),
        )
        .await;
    assert_eq!(st, 200, "{resumed_ics}");

    let today_utc = jiff::Timestamp::from_millisecond(steve_store::now())
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    let ymd = format!(
        "{:04}{:02}{:02}",
        today_utc.year(),
        today_utc.month(),
        today_utc.day()
    );
    let sample_ics = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Steve//Test//EN\r\nBEGIN:VEVENT\r\nUID:wrapped-1@example.test\r\nDTSTART:{ymd}T090000Z\r\nDTEND:{ymd}T100000Z\r\nSUMMARY:Wrapped ICS Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    let (st, uploaded) = e
        .call(
            "PUT",
            &format!("/api/calendar/sources/{ics_conn}/ics"),
            Some(json!({"name": "wrapped.ics", "text": sample_ics})),
        )
        .await;
    assert_eq!(st, 200, "{uploaded}");
    let uploaded = if uploaded["calendars"].as_array().unwrap().is_empty() {
        let (st, synced) = e
            .call(
                "POST",
                &format!("/api/calendar/sources/{ics_conn}/sync"),
                None,
            )
            .await;
        assert_eq!(st, 200, "{synced}");
        synced
    } else {
        uploaded
    };
    let ics_cals = uploaded["calendars"].as_array().unwrap();
    assert_eq!(ics_cals.len(), 1, "{uploaded}");
    let ics_cal_id = ics_cals[0]["id"].as_str().unwrap().to_string();

    let (st, repaused_ics) = e
        .call(
            "PATCH",
            &format!("/api/connections/{ics_conn}"),
            Some(json!({"paused": true})),
        )
        .await;
    assert_eq!(st, 200, "{repaused_ics}");

    let (st, single_synced_ics) = e
        .call("GET", &format!("/api/calendar/sources/{ics_conn}"), None)
        .await;
    assert_eq!(st, 200, "{single_synced_ics}");
    assert_eq!(single_synced_ics["status"], "paused");
    assert_eq!(single_synced_ics["read_only"], true);
    assert!(
        single_synced_ics["last_synced_at"].is_i64(),
        "{single_synced_ics}"
    );
    assert_eq!(single_synced_ics["calendars"].as_array().unwrap().len(), 1);
    assert_eq!(single_synced_ics["features"], expected_ics_features);

    for (method, path, body) in [
        (
            "POST",
            format!("/api/calendar/sources/{ics_conn}/sync"),
            None,
        ),
        (
            "PUT",
            format!("/api/calendar/sources/{ics_conn}/ics"),
            Some(json!({"name": "b.ics", "text": empty_ics})),
        ),
        (
            "PATCH",
            format!("/api/calendar/calendars/{ics_cal_id}"),
            Some(json!({"color": "#8b5cf6"})),
        ),
    ] {
        let (st, err) = e.call(method, &path, body).await;
        assert_eq!(st, 409, "{method} {path}: {err}");
        assert_eq!(err["reason"], "calendar.paused");
    }

    // 3) Synced paused built-in cal_demo connection (wrapped in LocalizedCalendar<DemoSource>).
    let (st, created_demo) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter": "cal_demo", "fields": {}})),
        )
        .await;
    assert_eq!(st, 200, "{created_demo}");
    let demo_conn = created_demo["id"].as_str().unwrap().to_string();

    eventually("wrapped cal_demo completes initial background sync", || {
        let e = &e;
        let demo_conn = demo_conn.clone();
        async move {
            let (st, src) = e
                .call("GET", &format!("/api/calendar/sources/{demo_conn}"), None)
                .await;
            st == 200
                && src["calendars"].as_array().is_some_and(|cals| {
                    !cals.is_empty() && cals.iter().all(|c| c["synced_at"].is_i64())
                })
        }
    })
    .await;

    let (st, paused_demo) = e
        .call(
            "PATCH",
            &format!("/api/connections/{demo_conn}"),
            Some(json!({"paused": true})),
        )
        .await;
    assert_eq!(st, 200, "{paused_demo}");
    assert_eq!(paused_demo["status"], "paused");

    let expected_demo_features = json!(["freebusy", "ical_uid", "instances"]);
    let (st, all_sources) = e.call("GET", "/api/calendar/sources", None).await;
    assert_eq!(st, 200, "{all_sources}");
    let demo_list_entry = all_sources
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["connection_id"] == demo_conn)
        .unwrap_or_else(|| panic!("paused cal_demo source missing from {all_sources}"));
    assert_eq!(demo_list_entry["status"], "paused");
    assert_eq!(demo_list_entry["read_only"], true);
    assert!(
        demo_list_entry["last_synced_at"].is_i64(),
        "{demo_list_entry}"
    );
    assert_eq!(demo_list_entry["features"], expected_demo_features);

    let (st, demo_single) = e
        .call("GET", &format!("/api/calendar/sources/{demo_conn}"), None)
        .await;
    assert_eq!(st, 200, "{demo_single}");
    assert_eq!(demo_single["status"], "paused");
    assert_eq!(demo_single["read_only"], true);
    assert!(demo_single["last_synced_at"].is_i64(), "{demo_single}");
    assert_eq!(demo_single["features"], expected_demo_features);
    let demo_cal_id = demo_single["calendars"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    for (method, path, body) in [
        (
            "POST",
            format!("/api/calendar/sources/{demo_conn}/sync"),
            None,
        ),
        (
            "PATCH",
            format!("/api/calendar/calendars/{demo_cal_id}"),
            Some(json!({"color": "#8b5cf6"})),
        ),
    ] {
        let (st, err) = e.call(method, &path, body).await;
        assert_eq!(st, 409, "{method} {path}: {err}");
        assert_eq!(err["reason"], "calendar.paused");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_command_turn_exposes_scoped_calendar_tools_only_with_cal_read() {
    use steve_channel_api::{ExternalBoundary, SpaceKind};
    use steve_channels::disclosure::{AudienceReason, AudienceScope, evaluate_space_audience};
    use steve_store::calendar::{CalRow, CalendarRepo, EventRow};
    use steve_store::channel_spaces::{registration, v2 as space_v2};

    let fake_cal = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_cal.set_plugin_id("calcmd_ext");
    fake_cal.set_realm("realm_calcmd_ext");
    fake_cal.declare_extra_profile(ProfileDecl {
        id: "calendar.v1".into(),
        spec_version: 1,
        capabilities: vec!["cal.read".into(), "instances".into()],
    });

    let fake_im_only = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake_im_only.set_plugin_id("calcmd_im_only");
    fake_im_only.set_realm("realm_calcmd_im_only");

    let e = start_with(&[("STEVE_CALENDAR_DEMO", "1".into())]).await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (me_id, me_party) = owner(&e).await;

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let now = steve_store::now();
    let day = store
        .read(|r| -> steve_store::Result<_> {
            let tz = steve_calendar::query::user_tz(r, "default", &me_id)?;
            Ok(steve_calendar::query::range(None, None, tz, now).unwrap())
        })
        .unwrap();
    let noon = (day.from_ms + day.to_ms) / 2;

    fake_cal.set_profile_handler(move |req| match (req.profile.as_str(), req.method.as_str()) {
        ("calendar.v1", "cal.calendars.list") => Ok(json!({
            "calendars": [
                {"id": "primary", "name": "Owner Primary", "role": "owner"},
                {"id": "colleague", "name": "Colleague Busy", "role": "free_busy", "owner": {"name": "Colleague"}}
            ]
        })),
        ("calendar.v1", "cal.events.list") => {
            let args: Value = serde_json::to_value(&req.arguments).unwrap_or(Value::Null);
            let cal = args["calendar"].as_str().unwrap_or_default();
            if cal == "primary" {
                Ok(json!({
                    "events": [{
                        "id": "ev_today_owner",
                        "title": "今日评审会",
                        "start": {"ms": noon},
                        "end": {"ms": noon + 1_800_000}
                    }]
                }))
            } else {
                Ok(json!({
                    "events": [{
                        "id": "ev_today_colleague",
                        "title": "同事内部会",
                        "start": {"ms": noon + 1_800_000},
                        "end": {"ms": noon + 3_600_000}
                    }]
                }))
            }
        }
        _ => Err(ChannelError::invalid_field("method", "unknown")),
    });

    let server_cal = WsChannelServer::start(TOKEN, fake_cal).await.unwrap();
    let server_im = WsChannelServer::start(TOKEN, fake_im_only).await.unwrap();

    let (st, created_cal) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server_cal.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(st, 200, "{created_cal}");
    let conn_ext = created_cal["id"].as_str().unwrap().to_string();

    let (st, synced_cal) = e
        .call(
            "POST",
            &format!("/api/calendar/sources/{conn_ext}/sync"),
            None,
        )
        .await;
    assert_eq!(st, 200, "{synced_cal}");

    let (st, created_demo) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"cal_demo","fields":{}})),
        )
        .await;
    assert_eq!(st, 200, "{created_demo}");
    let conn_demo = created_demo["id"].as_str().unwrap().to_string();
    let (st, synced_demo) = e
        .call(
            "POST",
            &format!("/api/calendar/sources/{conn_demo}/sync"),
            None,
        )
        .await;
    assert_eq!(st, 200, "{synced_demo}");
    let demo_event_titles: Vec<String> = store
        .read(|r| {
            let mut titles = Vec::new();
            for c in CalendarRepo::new(r).of_connection(&conn_demo)? {
                for ev in CalendarRepo::new(r).events_of(&c.id)? {
                    if let Some(t) = ev.title {
                        titles.push(t);
                    }
                }
            }
            Ok::<_, steve_store::StoreError>(titles)
        })
        .unwrap();
    assert!(!demo_event_titles.is_empty());

    let (st, created_im) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server_im.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(st, 200, "{created_im}");
    let conn_im_only = created_im["id"].as_str().unwrap().to_string();
    assert_ne!(conn_ext, conn_im_only);

    // Seed colleague + foreign Hub user + foreign calendar event + v2 DM / external spaces.
    steve_store::testkit::channels::seed::people::seed_member_user(
        &store,
        "default",
        "u_peer_wired",
        "Colleague",
    )
    .unwrap();
    let (peer_party, dm_sp, peer_dm_sp, ext_sp, unverified_grp_sp, im_dm_sp, dm_none_user_sp) =
        store
            .write(
                |w| -> steve_store::Result<(
                    String,
                    String,
                    String,
                    String,
                    String,
                    String,
                    String,
                )> {
                    let mut peer_new = steve_store::NewParty::new("contact", "Colleague", &me_id);
                    peer_new.user_id = Some("u_peer_wired".to_owned());
                    let peer_party = w.contacts().insert("default", &peer_new)?.id;

                    let other_user = "usr_other_wired";
                    let other_cal_id = "cal_other_wired".to_owned();
                    CalendarRepo::new(w).insert_calendar(
                        &CalRow {
                            id: other_cal_id.clone(),
                            workspace_id: "default".into(),
                            connection_id: conn_ext.clone(),
                            owner_user: other_user.into(),
                            ext_id: "other_ext".into(),
                            name: "Other User Cal".into(),
                            color: None,
                            color_set: false,
                            kind: "primary".into(),
                            role: "owner".into(),
                            share: "private".into(),
                            party_id: None,
                            party_set: false,
                            detail: "full".into(),
                            enabled: true,
                            tz: Some("Asia/Shanghai".into()),
                            sync_cursor: None,
                            synced_at: Some(now),
                            full_at: Some(now),
                            sync_state: "ok".into(),
                            sync_error: None,
                            gone: false,
                        },
                        now,
                    )?;
                    CalendarRepo::new(w).write_event(
                        &EventRow {
                            id: "ev_other_user_wired".into(),
                            calendar_id: other_cal_id,
                            workspace_id: "default".into(),
                            owner_user: other_user.into(),
                            ext_id: "ext_other".into(),
                            ical_uid: None,
                            title: Some("他人私有日程".into()),
                            start_ms: noon,
                            end_ms: noon + 1_800_000,
                            status: "confirmed".into(),
                            ..Default::default()
                        },
                        &[],
                        now,
                    )?;

                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_ext,
                            kind: "dm",
                            external: "oc_wired_dm",
                            name: "",
                            member_count: 0,
                            bot_count: None,
                            membership_verified_conn: None,
                            has_external: false,
                            disclosure: "internal",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let dm_sp =
                        steve_store::channel_spaces::rows::by_chat(w, "default", "oc_wired_dm")?
                            .into_iter()
                            .find(|s| s.connection_id == conn_ext)
                            .unwrap()
                            .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &dm_sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::Unknown,
                            members_complete: false,
                            member_count: None,
                            human_member_count: None,
                            bot_member_count: None,
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;

                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_ext,
                            kind: "dm",
                            external: "oc_wired_peer_dm",
                            name: "",
                            member_count: 0,
                            bot_count: None,
                            membership_verified_conn: None,
                            has_external: false,
                            disclosure: "internal",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let peer_dm_sp = steve_store::channel_spaces::rows::by_chat(
                        w,
                        "default",
                        "oc_wired_peer_dm",
                    )?
                    .into_iter()
                    .find(|s| s.connection_id == conn_ext)
                    .unwrap()
                    .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &peer_dm_sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::Unknown,
                            members_complete: false,
                            member_count: None,
                            human_member_count: None,
                            bot_member_count: None,
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;

                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_ext,
                            kind: "group",
                            external: "oc_wired_ext",
                            name: "External Group",
                            member_count: 2,
                            bot_count: None,
                            membership_verified_conn: None,
                            has_external: true,
                            disclosure: "public",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let ext_sp =
                        steve_store::channel_spaces::rows::by_chat(w, "default", "oc_wired_ext")?
                            .into_iter()
                            .find(|s| s.connection_id == conn_ext)
                            .unwrap()
                            .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &ext_sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::HasExternal,
                            members_complete: true,
                            member_count: Some(2),
                            human_member_count: Some(2),
                            bot_member_count: Some(0),
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;

                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_ext,
                            kind: "group",
                            external: "oc_wired_unverified_grp",
                            name: "Unverified Group",
                            member_count: 0,
                            bot_count: None,
                            membership_verified_conn: None,
                            has_external: false,
                            disclosure: "internal",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let unverified_grp_sp = steve_store::channel_spaces::rows::by_chat(
                        w,
                        "default",
                        "oc_wired_unverified_grp",
                    )?
                    .into_iter()
                    .find(|s| s.connection_id == conn_ext)
                    .unwrap()
                    .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &unverified_grp_sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::Unknown,
                            members_complete: false,
                            member_count: None,
                            human_member_count: None,
                            bot_member_count: None,
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;

                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_im_only,
                            kind: "dm",
                            external: "oc_wired_im_dm",
                            name: "",
                            member_count: 0,
                            bot_count: None,
                            membership_verified_conn: None,
                            has_external: false,
                            disclosure: "internal",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let im_dm_sp =
                        steve_store::channel_spaces::rows::by_chat(w, "default", "oc_wired_im_dm")?
                            .into_iter()
                            .find(|s| s.connection_id == conn_im_only)
                            .unwrap()
                            .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &im_dm_sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::Unknown,
                            members_complete: false,
                            member_count: None,
                            human_member_count: None,
                            bot_member_count: None,
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;
                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_ext,
                            kind: "dm",
                            external: "oc_wired_owner_dm_none_user",
                            name: "",
                            member_count: 0,
                            bot_count: None,
                            membership_verified_conn: None,
                            has_external: false,
                            disclosure: "internal",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let dm_none_user_sp = steve_store::channel_spaces::rows::by_chat(
                        w,
                        "default",
                        "oc_wired_owner_dm_none_user",
                    )?
                    .into_iter()
                    .find(|s| s.connection_id == conn_ext)
                    .unwrap()
                    .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &dm_none_user_sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::Unknown,
                            members_complete: false,
                            member_count: None,
                            human_member_count: None,
                            bot_member_count: None,
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;
                    let _ = SpaceKind::Direct;
                    Ok((
                        peer_party,
                        dm_sp,
                        peer_dm_sp,
                        ext_sp,
                        unverified_grp_sp,
                        im_dm_sp,
                        dm_none_user_sp,
                    ))
                },
            )
            .unwrap();

    // Confirm fail-closed audience scope still reports SpaceOnly / MembersIncomplete / 0.
    let eval_dm = store
        .read(|r| {
            let row = steve_store::channel_spaces::rows::get(r, &dm_sp)?.unwrap();
            let acc = steve_store::Connections(r)
                .get(&conn_ext)?
                .unwrap()
                .account_id;
            evaluate_space_audience(r, &row, &acc, &me_id, now)
        })
        .unwrap();
    assert_eq!(eval_dm.scope, AudienceScope::SpaceOnly);
    assert_eq!(eval_dm.reason, AudienceReason::MembersIncomplete);
    assert_eq!(eval_dm.expected_people, 0);

    let seed_cmd_run = |space_id: &str,
                        conn_id: &str,
                        party_id: &str,
                        start: bool,
                        uid: Option<&str>,
                        tok: &str| {
        let conv = format!("chan:{space_id}");
        let meta = json!({
            "chan": {
                "message": format!("cm_{tok}"),
                "space": space_id,
                "connection": conn_id,
                "mode": "self",
                "system": "ext_ws",
                "provider": "feishu",
                "space_name": "DM",
                "kind": "dm",
                "sender": "Tester",
                "party": party_id,
                "act": "reply",
                "command": true,
                "owner_only": false,
                "start": start,
            }
        });
        let origin_id = store
            .messages()
            .add("default", "me", "/a 看下我今天的日程", None, &meta, &conv)
            .unwrap();
        store
            .write(|w| {
                let _ = steve_store::thread::enqueue_revision(
                    w,
                    &steve_store::NewRevisionTask {
                        ws: "default",
                        space: &conv,
                        origin_message_id: &origin_id,
                        user_id: uid,
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        refs_json: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let lease = steve_store::uid("lease");
                let claimed = steve_store::thread::claim_head(w, "default", &conv, &lease, now)?
                    .expect("claimed research task");
                steve_store::thread::set_task_token(
                    w,
                    &claimed.id,
                    &lease,
                    claimed.generation,
                    Some(&steve_store::sha(tok)),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
    };

    seed_cmd_run(
        &dm_sp,
        &conn_ext,
        &me_party,
        true,
        Some(&me_id),
        "tok-owner-dm",
    );
    seed_cmd_run(
        &peer_dm_sp,
        &conn_ext,
        &peer_party,
        false,
        None,
        "tok-peer-dm",
    );
    seed_cmd_run(
        &im_dm_sp,
        &conn_im_only,
        &me_party,
        true,
        Some(&me_id),
        "tok-im-only",
    );
    seed_cmd_run(
        &ext_sp,
        &conn_ext,
        &me_party,
        true,
        Some(&me_id),
        "tok-ext-space",
    );
    seed_cmd_run(
        &unverified_grp_sp,
        &conn_ext,
        &me_party,
        true,
        Some(&me_id),
        "tok-unverified-group",
    );
    seed_cmd_run(
        &dm_none_user_sp,
        &conn_ext,
        &me_party,
        true,
        None,
        "tok-none-user",
    );

    async fn list_tools(e: &Env, tok: &str) -> Vec<Value> {
        let v = rpc(
            e,
            tok,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
        v["result"]["tools"].as_array().unwrap().clone()
    }
    let tool_names = |tools_arr: &[Value]| -> Vec<String> {
        tools_arr
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect()
    };

    // 1) Owner `/a` with `cal.read` ON sees Tier B/C read-only calendar, IM, and connector registry tools.
    let listed_on = list_tools(&e, "tok-owner-dm").await;
    let names_on = tool_names(&listed_on);
    for expected in steve_calendar::tools::READ_ONLY {
        assert!(
            names_on.iter().any(|n| n == expected),
            "missing {expected} in {names_on:?}"
        );
    }
    for expected in [
        "steve_im_history",
        "steve_im_thread",
        "steve_im_media",
        "steve_im_read",
        "steve_tools_search",
        "steve_tool_call",
    ] {
        assert!(
            names_on.iter().any(|n| n == expected),
            "missing {expected} in {names_on:?}"
        );
    }
    for forbidden in [
        "steve_deliver",
        "steve_reply_source",
        "steve_mail_draft",
        "steve_todo_add",
        "steve_secret_list",
        "steve_onboard_complete",
    ] {
        assert!(
            !names_on.iter().any(|n| n == forbidden),
            "forbidden {forbidden}"
        );
    }
    for t in listed_on.iter().filter(|t| {
        let name = t["name"].as_str().unwrap_or_default();
        steve_calendar::tools::handles(name)
            || matches!(
                name,
                "steve_im_history" | "steve_im_read" | "steve_tools_search" | "steve_tool_call"
            )
    }) {
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{t}");
        assert_eq!(t["annotations"]["destructiveHint"], false, "{t}");
    }

    let agenda_res = rpc(
        &e,
        "tok-owner-dm",
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "steve_calendar_agenda", "arguments": {}}}),
    )
    .await;
    assert_ne!(agenda_res["result"]["isError"], true, "{agenda_res}");
    let agenda_body: Value =
        serde_json::from_str(agenda_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let shown_titles: Vec<&str> = agenda_body["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ev| ev["title"].as_str())
        .collect();
    assert!(shown_titles.contains(&"今日评审会"), "{agenda_body}");
    assert!(!shown_titles.contains(&"他人私有日程"), "{agenda_body}");
    assert!(!shown_titles.contains(&"同事内部会"), "{agenda_body}");
    for demo_t in &demo_event_titles {
        assert!(!shown_titles.contains(&demo_t.as_str()), "{agenda_body}");
    }

    let other_busy = rpc(
        &e,
        "tok-owner-dm",
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "steve_calendar_find_time", "arguments": {"people": ["Colleague"], "duration_min": 30}}}),
    )
    .await;
    assert_eq!(other_busy["result"]["isError"], true, "{other_busy}");

    let write_refused = rpc(
        &e,
        "tok-owner-dm",
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "steve_deliver", "arguments": {"summary": "x", "outputs": [], "checks": []}}}),
    )
    .await;
    assert_eq!(write_refused["result"]["isError"], true, "{write_refused}");

    // 2) Turn `cal.read` OFF -> calendar tools disappear and calls are refused immediately.
    let (st, _) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn_ext}"),
            Some(json!({"caps": ["msg.receive"]})),
        )
        .await;
    assert_eq!(st, 200);
    let names_off = tool_names(&list_tools(&e, "tok-owner-dm").await);
    for cal_tool in steve_calendar::tools::READ_ONLY {
        assert!(!names_off.iter().any(|n| n == cal_tool), "{names_off:?}");
    }
    let denied_off = rpc(
        &e,
        "tok-owner-dm",
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "steve_calendar_agenda", "arguments": {}}}),
    )
    .await;
    assert_eq!(denied_off["result"]["isError"], true, "{denied_off}");

    // Re-enable `cal.read` -> calendar tools return.
    let (st, _) = e
        .call(
            "PATCH",
            &format!("/api/connections/{conn_ext}"),
            Some(json!({"caps": ["msg.receive", "cal.read"]})),
        )
        .await;
    assert_eq!(st, 200);
    let names_back = tool_names(&list_tools(&e, "tok-owner-dm").await);
    assert!(names_back.iter().any(|n| n == "steve_calendar_agenda"));

    // 3) Non-owner `/a`, connection without `cal.read`, and `run.user_id = None` still refuse calendar tools.
    for tok in ["tok-peer-dm", "tok-im-only", "tok-none-user"] {
        let names = tool_names(&list_tools(&e, tok).await);
        for cal_tool in steve_calendar::tools::READ_ONLY {
            assert!(
                !names.iter().any(|n| n == cal_tool),
                "{tok} must not list {cal_tool}: {names:?}"
            );
        }
        let denied = rpc(
            &e,
            tok,
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "steve_calendar_agenda", "arguments": {}}}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true, "{tok}: {denied}");
    }
    for tok in ["tok-peer-dm", "tok-none-user"] {
        let names = tool_names(&list_tools(&e, tok).await);
        assert!(
            !names
                .iter()
                .any(|n| n == "steve_tool_call" || n == "steve_tools_search"),
            "{tok} must not list registry tools: {names:?}"
        );
    }

    // 4) Tier C default-ON opens read-only tools in `HasExternal` and `ExternalBoundary::Unknown` spaces
    //    (still excluding `steve_secret_list`), and turning the Tier C switch OFF restricts them
    //    (plus unverified DMs) to Tier A own-space IM tools only.
    for tok in ["tok-ext-space", "tok-unverified-group"] {
        let names = tool_names(&list_tools(&e, tok).await);
        assert!(
            names.iter().any(|n| n == "steve_calendar_agenda"),
            "{tok}: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "steve_tools_search"),
            "{tok}: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "steve_tool_call"),
            "{tok}: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "steve_im_history"),
            "{tok}: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "steve_secret_list"),
            "{tok}: {names:?}"
        );
        let agenda = rpc(
            &e,
            tok,
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "steve_calendar_agenda", "arguments": {}}}),
        )
        .await;
        assert_ne!(agenda["result"]["isError"], true, "{tok}: {agenda}");
    }

    e.tools
        .channels
        .set_allow_external_command_cross_source_tools(false);
    for tok in ["tok-owner-dm", "tok-ext-space", "tok-unverified-group"] {
        let mut names = tool_names(&list_tools(&e, tok).await);
        names.sort();
        assert_eq!(
            names,
            vec![
                "steve_im_history".to_string(),
                "steve_im_media".to_string(),
                "steve_im_thread".to_string(),
            ],
            "switch OFF must confine {tok} to Tier A own-space tools"
        );
        for refused in [
            "steve_calendar_agenda",
            "steve_tools_search",
            "steve_tool_call",
            "steve_im_read",
            "steve_knowledge_search",
        ] {
            let denied = rpc(
                &e,
                tok,
                json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": refused, "arguments": {}}}),
            )
            .await;
            assert_eq!(
                denied["result"]["isError"], true,
                "{tok} {refused}: {denied}"
            );
        }
    }
    e.tools
        .channels
        .set_allow_external_command_cross_source_tools(true);
}

#[tokio::test(flavor = "multi_thread")]
async fn tier_b_read_only_registry_connectors_and_disclosure_backstop_e2e() {
    use steve_channel_api::{ExternalBoundary, SpaceKind};
    use steve_channels::conversations::conv_space;
    use steve_store::channel_spaces::{registration, v2 as space_v2};

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_plugin_id("tierb_ext");
    fake.set_realm("realm_tierb_ext");
    fake.declare_extra_profile(ProfileDecl {
        id: "workspace_ops.v1".into(),
        spec_version: 1,
        capabilities: vec!["search".into(), "read".into(), "write".into()],
    });
    let big_body = "X_OVERSIZED_CONNECTOR_BODY_".repeat(11_000);
    let big_body_ret = big_body.clone();
    fake.set_profile_handler(move |req| match (req.profile.as_str(), req.method.as_str()) {
        ("workspace_ops.v1", "ops.manifest") => Ok(json!({
            "id": "tierb_fixture",
            "operations": [
                {
                    "name": "search",
                    "description": "Search fixture docs",
                    "capability": "search",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"query": {"type": "string"}},
                        "required": ["query"],
                        "additionalProperties": false
                    },
                    "annotations": {
                        "readOnlyHint": true,
                        "steve": {"resources": ["document"]}
                    }
                },
                {
                    "name": "read",
                    "description": "Read fixture doc",
                    "capability": "read",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"reference": {"type": "string"}},
                        "required": ["reference"],
                        "additionalProperties": false
                    },
                    "bindings": {"reference": "reference"},
                    "annotations": {
                        "readOnlyHint": true,
                        "steve": {"resources": ["document"]}
                    }
                },
                {
                    "name": "big_read",
                    "description": "Read huge fixture payload",
                    "capability": "read",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"reference": {"type": "string"}},
                        "required": ["reference"],
                        "additionalProperties": false
                    },
                    "bindings": {"reference": "reference"},
                    "annotations": {
                        "readOnlyHint": true,
                        "steve": {"resources": ["document"]}
                    }
                },
                {
                    "name": "read_as_you",
                    "description": "Read strictly as_you (must stay blocked in /a)",
                    "capability": "read",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"reference": {"type": "string"}},
                        "required": ["reference"],
                        "additionalProperties": false
                    },
                    "bindings": {"reference": "reference"},
                    "annotations": {
                        "readOnlyHint": true,
                        "steve": {"resources": ["document"], "asYou": true}
                    }
                },
                {
                    "name": "update",
                    "description": "Write fixture doc",
                    "capability": "write",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"reference": {"type": "string"}, "text": {"type": "string"}},
                        "required": ["reference", "text"],
                        "additionalProperties": false
                    },
                    "bindings": {"reference": "reference"},
                    "annotations": {
                        "readOnlyHint": false,
                        "destructiveHint": true,
                        "steve": {"resources": ["document"], "asYou": true}
                    }
                }
            ]
        })),
        ("workspace_ops.v1", "ops.call") => {
            let args: Value = serde_json::to_value(&req.arguments).unwrap_or(Value::Null);
            match args["name"].as_str().unwrap_or("") {
                "search" => Ok(json!({"references": [{
                    "kind": "reference",
                    "external_id": "doc-secret-9",
                    "original_type": "document",
                    "title": "Q4 薪酬规划草案"
                }]})),
                "read" => Ok(json!({"content": [{"type": "text", "text": "CONNECTOR_CONFIDENTIAL_DETAIL"}]})),
                "big_read" => Ok(json!({"content": [{"type": "text", "text": big_body_ret}]})),
                _ => Ok(json!({"ok": true})),
            }
        }
        _ => Err(ChannelError::invalid_field("method", "unknown")),
    });

    let server = WsChannelServer::start(TOKEN, fake).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (me_id, me_party) = owner(&e).await;

    let (st, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(st, 200, "{created}");
    let conn_id = created["id"].as_str().unwrap().to_string();

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let now = steve_store::now();
    let (priv_sp, ext_sp) = store
        .write(|w| -> steve_store::Result<(String, String)> {
            registration::create(
                w,
                &registration::Space {
                    ws: "default",
                    system: "ext_ws",
                    connection: &conn_id,
                    kind: "dm",
                    external: "oc_tierb_priv_dm",
                    name: "",
                    member_count: 1,
                    bot_count: Some(0),
                    membership_verified_conn: Some(&conn_id),
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now,
                },
            )?;
            let priv_sp =
                steve_store::channel_spaces::rows::by_chat(w, "default", "oc_tierb_priv_dm")?
                    .into_iter()
                    .find(|s| s.connection_id == conn_id)
                    .unwrap()
                    .id;
            let own_acc_id = steve_store::Connections(w)
                .get(&conn_id)?
                .unwrap()
                .account_id;
            steve_store::channel_spaces::members::add(
                w,
                "default",
                &priv_sp,
                &own_acc_id,
                "member",
                now,
            )?;
            space_v2::update_meta(
                w,
                "default",
                &priv_sp,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(1),
                    human_member_count: Some(1),
                    bot_member_count: Some(0),
                    verified_conn: Some(&conn_id),
                },
                steve_types::SpaceEventKind::Data,
                now,
            )?;

            registration::create(
                w,
                &registration::Space {
                    ws: "default",
                    system: "ext_ws",
                    connection: &conn_id,
                    kind: "group",
                    external: "oc_tierb_ext_grp",
                    name: "Tier B External Group",
                    member_count: 3,
                    bot_count: Some(0),
                    membership_verified_conn: Some(&conn_id),
                    has_external: true,
                    disclosure: "public",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now,
                },
            )?;
            let ext_sp =
                steve_store::channel_spaces::rows::by_chat(w, "default", "oc_tierb_ext_grp")?
                    .into_iter()
                    .find(|s| s.connection_id == conn_id)
                    .unwrap()
                    .id;
            space_v2::update_meta(
                w,
                "default",
                &ext_sp,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::HasExternal,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(3),
                    bot_member_count: Some(0),
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now,
            )?;
            let _ = SpaceKind::Group;
            Ok((priv_sp, ext_sp))
        })
        .unwrap();

    let seed_turn = |sp: &str, owner_only: bool, tok: &str| -> (String, String) {
        let conv = conv_space(sp);
        let meta = json!({
            "chan": {
                "message": format!("cm_{tok}"),
                "space": sp,
                "connection": conn_id,
                "mode": "self",
                "system": "ext_ws",
                "provider": "feishu",
                "kind": if owner_only { "dm" } else { "group" },
                "sender": "Owner",
                "party": me_party,
                "act": "reply",
                "command": true,
                "owner_only": owner_only,
                "start": true,
            }
        });
        let origin_id = store
            .messages()
            .add("default", "me", "/a 查下飞书文档", None, &meta, &conv)
            .unwrap();
        let run_id = store
            .write(|w| {
                let _ = steve_store::thread::enqueue_revision(
                    w,
                    &steve_store::NewRevisionTask {
                        ws: "default",
                        space: &conv,
                        origin_message_id: &origin_id,
                        user_id: Some(&me_id),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        refs_json: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let lease = steve_store::uid("lease");
                let claimed = steve_store::thread::claim_head(w, "default", &conv, &lease, now)?
                    .expect("claimed research task");
                steve_store::thread::set_task_token(
                    w,
                    &claimed.id,
                    &lease,
                    claimed.generation,
                    Some(&steve_store::sha(tok)),
                )?;
                Ok::<_, steve_store::StoreError>(claimed.id)
            })
            .unwrap();
        (origin_id, run_id)
    };

    let _priv_turn = seed_turn(&priv_sp, true, "tok-tierb-priv");
    let (ext_origin, ext_run_id) = seed_turn(&ext_sp, false, "tok-tierb-ext");

    // 1) `steve_tools_search` refuses `kind: "write"`.
    let write_search = rpc(
        &e,
        "tok-tierb-ext",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "steve_tools_search", "arguments": {"kind": "write"}}}),
    )
    .await;
    assert_eq!(write_search["result"]["isError"], true, "{write_search}");

    // 2) Discovery lists read-only non-asYou connector ops & standalone read builtins only
    //    (excludes `update`, `read_as_you`, session-only tools, and external `steve_secret_list`).
    let ext_search = rpc(
        &e,
        "tok-tierb-ext",
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "steve_tools_search", "arguments": {"limit": 25}}}),
    )
    .await;
    assert_ne!(ext_search["result"]["isError"], true, "{ext_search}");
    let ext_found: Value =
        serde_json::from_str(ext_search["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let ext_names: Vec<String> = ext_found["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    let search_op = steve_channels::connector::tool_name(&conn_id, "search");
    let read_op = steve_channels::connector::tool_name(&conn_id, "read");
    let big_read_op = steve_channels::connector::tool_name(&conn_id, "big_read");
    let update_op = steve_channels::connector::tool_name(&conn_id, "update");
    let read_as_you_op = steve_channels::connector::tool_name(&conn_id, "read_as_you");
    assert!(ext_names.contains(&search_op), "{ext_names:?}");
    assert!(ext_names.contains(&read_op), "{ext_names:?}");
    assert!(ext_names.contains(&big_read_op), "{ext_names:?}");
    assert!(
        ext_names.iter().any(|n| n == "steve_knowledge_search"),
        "{ext_names:?}"
    );
    assert!(
        ext_names.iter().any(|n| n == "steve_im_read"),
        "{ext_names:?}"
    );
    assert!(!ext_names.contains(&update_op), "{ext_names:?}");
    assert!(!ext_names.contains(&read_as_you_op), "{ext_names:?}");
    for banned in [
        "steve_event_get",
        "steve_digest_read",
        "steve_mail_read",
        "steve_secret_list",
    ] {
        assert!(
            !ext_names.iter().any(|n| n == banned),
            "unexpected {banned} in {ext_names:?}"
        );
    }

    // Verified `Private` owner DM includes `steve_secret_list` in registry search.
    let priv_search = rpc(
        &e,
        "tok-tierb-priv",
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "steve_tools_search", "arguments": {"query": "secret", "limit": 25}}}),
    )
    .await;
    let priv_found: Value = serde_json::from_str(
        priv_search["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(
        priv_found["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "steve_secret_list"),
        "{priv_found}"
    );

    // 3) Execute read-only connector search -> read -> big_read (assert bounded via `bound_result`).
    let s_res = rpc(
        &e,
        "tok-tierb-ext",
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "steve_tool_call", "arguments": {"name": search_op, "arguments": {"query": "薪酬"}}}}),
    )
    .await;
    assert_ne!(s_res["result"]["isError"], true, "{s_res}");
    let s_json: Value =
        serde_json::from_str(s_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let doc_ref = s_json["references"][0]["reference_id"].as_str().unwrap();

    let r_res = rpc(
        &e,
        "tok-tierb-ext",
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "steve_tool_call", "arguments": {"name": read_op, "arguments": {"reference": doc_ref}}}}),
    )
    .await;
    assert_ne!(r_res["result"]["isError"], true, "{r_res}");
    assert!(
        r_res["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("CONNECTOR_CONFIDENTIAL_DETAIL")
    );

    let big_res = rpc(
        &e,
        "tok-tierb-ext",
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "steve_tool_call", "arguments": {"name": big_read_op, "arguments": {"reference": doc_ref}}}}),
    )
    .await;
    assert_ne!(big_res["result"]["isError"], true, "{big_res}");
    let big_text = big_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        big_text.len() < big_body.len() && big_text.contains("[Steve cut this "),
        "oversized HTTP /mcp result must be capped by bound_result (len={}): {}",
        big_text.len(),
        big_text.chars().take(200).collect::<String>()
    );

    // Refuses write, asYou, `steve_mail_attachment`, and non-private `steve_secret_list`.
    for (bad_name, bad_args) in [
        (
            update_op.as_str(),
            json!({"reference": "doc-secret-9", "text": "hack"}),
        ),
        (
            read_as_you_op.as_str(),
            json!({"reference": "doc-secret-9"}),
        ),
        (
            "steve_mail_attachment",
            json!({"message_id": "m1", "attachment_id": "a1"}),
        ),
        ("steve_secret_list", json!({})),
    ] {
        let refused = rpc(
        &e,
            "tok-tierb-ext",
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "steve_tool_call", "arguments": {"name": bad_name, "arguments": bad_args}}}),
        )
        .await;
        assert_eq!(refused["result"]["isError"], true, "{bad_name}: {refused}");
    }

    // `steve_secret_list` is allowed inside verified `Private` owner DM.
    let priv_secret = rpc(
        &e,
        "tok-tierb-priv",
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "steve_tool_call", "arguments": {"name": "steve_secret_list", "arguments": {}}}}),
    )
    .await;
    assert_ne!(priv_secret["result"]["isError"], true, "{priv_secret}");

    // Verify `record_command_audit` persisted private `tool_result` disclosure knowledge AND
    // external audit entries (tool + boundary, without arg/body text leakage) on `ext_origin`.
    let origin_msg = store.messages().get(&ext_origin).unwrap().unwrap();
    let recorded_knowledge = origin_msg.meta["chan_tool_uses"]["knowledge"]
        .as_array()
        .expect("recorded tool_knowledge");
    assert!(
        recorded_knowledge.iter().any(|k| {
            k["level"] == "reasoning"
                && k["visibility"] == "private"
                && k["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("CONNECTOR_CONFIDENTIAL_DETAIL"))
        }),
        "connector tool_result must persist with private/reasoning disclosure markings: {recorded_knowledge:?}"
    );
    let audit = e
        .tools
        .channels
        .conv_command_tool_audit("default", &ext_origin, &ext_run_id)
        .unwrap();
    assert!(
        audit.iter().any(|a| {
            a.tool == read_op && a.via_registry && a.boundary == "external" && a.outcome == "ok"
        }),
        "expected connector audit entry: {audit:?}"
    );

    // Turning Tier C switch OFF removes connector discovery/calls completely for `tok-tierb-ext`.
    e.tools
        .channels
        .set_allow_external_command_cross_source_tools(false);
    let tierc_off = rpc(
        &e,
        "tok-tierb-ext",
        json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "steve_tools_search", "arguments": {}}}),
    )
    .await;
    assert_eq!(tierc_off["result"]["isError"], true, "{tierc_off}");
    e.tools
        .channels
        .set_allow_external_command_cross_source_tools(true);
}

#[tokio::test(flavor = "multi_thread")]
async fn must_1_is_space_only_enforces_user_id_mismatch_and_missing_origin_with_tier_c_on() {
    use steve_channel_api::ExternalBoundary;
    use steve_channels::conversations::conv_space;
    use steve_store::channel_spaces::{registration, v2 as space_v2};

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_plugin_id("must1_ext");
    fake.set_realm("realm_must1_ext");
    let server = WsChannelServer::start(TOKEN, fake).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (me_id, me_party) = owner(&e).await;
    let peer_user = steve_store::Store::open(&e.db, steve_store::NoPublisher)
        .unwrap()
        .users()
        .create("peer_must1", "Peer", None, "member")
        .unwrap();

    let (st, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(st, 200, "{created}");
    let conn_id = created["id"].as_str().unwrap().to_string();

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let now = steve_store::now();
    let seed_ext_space_task =
        |ext_chat: &str, missing_origin: bool, uid: Option<&str>, tok: &str| {
            let sp = store
                .write(|w| -> steve_store::Result<String> {
                    registration::create(
                        w,
                        &registration::Space {
                            ws: "default",
                            system: "ext_ws",
                            connection: &conn_id,
                            kind: "group",
                            external: ext_chat,
                            name: "MUST-1 Ext Group",
                            member_count: 3,
                            bot_count: Some(0),
                            membership_verified_conn: Some(&conn_id),
                            has_external: true,
                            disclosure: "public",
                            participation_mode: steve_types::ParticipationMode::Active,
                            platform: Some("feishu"),
                            now,
                        },
                    )?;
                    let sp = steve_store::channel_spaces::rows::by_chat(w, "default", ext_chat)?
                        .into_iter()
                        .find(|s| s.connection_id == conn_id)
                        .unwrap()
                        .id;
                    space_v2::update_meta(
                        w,
                        "default",
                        &sp,
                        &space_v2::SpaceV2MetaUpdate {
                            avatar_asset_id: None,
                            native_url: None,
                            external_boundary: ExternalBoundary::HasExternal,
                            members_complete: true,
                            member_count: Some(3),
                            human_member_count: Some(3),
                            bot_member_count: Some(0),
                            verified_conn: None,
                        },
                        steve_types::SpaceEventKind::Data,
                        now,
                    )?;
                    Ok(sp)
                })
                .unwrap();

            let conv = conv_space(&sp);
            let origin_id = if missing_origin {
                format!("msg_nonexistent_{tok}")
            } else {
                store
                    .messages()
                    .add(
                        "default",
                        "me",
                        "/a 查外部群上下文",
                        None,
                        &json!({
                            "chan": {
                                "message": format!("cm_{tok}"),
                                "space": sp,
                                "connection": conn_id,
                                "mode": "self",
                                "system": "ext_ws",
                                "kind": "group",
                                "sender": "Owner",
                                "party": me_party,
                                "act": "reply",
                                "command": true,
                                "owner_only": false,
                                "start": true,
                            }
                        }),
                        &conv,
                    )
                    .unwrap()
            };
            store
                .write(|w| {
                    let _ = steve_store::thread::enqueue_revision(
                        w,
                        &steve_store::NewRevisionTask {
                            ws: "default",
                            space: &conv,
                            origin_message_id: &origin_id,
                            user_id: uid,
                            project_id: None,
                            conv_json: None,
                            to_item: None,
                            to_reply_to: None,
                            refs_json: None,
                            files_json: None,
                            mentions_json: None,
                            reply_to_message_id: None,
                            forced_kind: Some("research"),
                            route_json: None,
                            offer_json: None,
                            prev_receipt_id: None,
                            read_task_intent_key: None,
                        },
                    )?;
                    let lease = steve_store::uid("lease");
                    let claimed =
                        steve_store::thread::claim_head(w, "default", &conv, &lease, now)?
                            .expect("claimed research task");
                    steve_store::thread::set_task_token(
                        w,
                        &claimed.id,
                        &lease,
                        claimed.generation,
                        Some(&steve_store::sha(tok)),
                    )?;
                    Ok::<_, steve_store::StoreError>(())
                })
                .unwrap();
        };

    seed_ext_space_task("oc_must1_owner", false, Some(&me_id), "tok-must1-owner");
    seed_ext_space_task("oc_must1_none", false, None, "tok-must1-none-user");
    seed_ext_space_task(
        "oc_must1_other",
        false,
        Some(&peer_user),
        "tok-must1-other-user",
    );
    seed_ext_space_task(
        "oc_must1_missing",
        true,
        Some(&me_id),
        "tok-must1-missing-origin",
    );

    let list_names = |v: Value| -> Vec<String> {
        v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect()
    };

    // Sanity check: matching owner user_id with Tier C ON still sees workspace builtins & registry.
    let owner_tools = list_names(
        rpc(
            &e,
            "tok-must1-owner",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await,
    );
    assert!(
        owner_tools.iter().any(|n| n == "steve_knowledge_search"),
        "{owner_tools:?}"
    );
    assert!(
        owner_tools.iter().any(|n| n == "steve_tools_search"),
        "{owner_tools:?}"
    );

    // MUST-1: None user_id, mismatched user_id, and missing origin in a `chan:` space MUST fail closed
    // to space_only (excluding all default workspace builtins and cross-source tools).
    for (tok, expect_im) in [
        ("tok-must1-none-user", true),
        ("tok-must1-other-user", true),
        ("tok-must1-missing-origin", false),
    ] {
        let names = list_names(
            rpc(
                &e,
                tok,
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            )
            .await,
        );
        if expect_im {
            assert!(
                names.iter().any(|n| n == "steve_im_history"),
                "{tok}: {names:?}"
            );
        } else {
            assert!(
                names.is_empty(),
                "{tok}: expected empty tools, got {names:?}"
            );
        }
        for forbidden in [
            "steve_knowledge_search",
            "steve_knowledge_read",
            "steve_items_search",
            "steve_item_read",
            "steve_debug",
            "steve_sessions_list",
            "steve_bots_list",
            "steve_nodes_list",
            "steve_tools_search",
            "steve_tool_call",
            "steve_im_read",
            "steve_calendar_agenda",
        ] {
            assert!(
                !names.iter().any(|n| n == forbidden),
                "MUST-1 leaked {forbidden} to {tok}: {names:?}"
            );
        }
        for (tool, args) in [
            ("steve_knowledge_search", json!({"query": "secret"})),
            ("steve_items_search", json!({"query": "test"})),
            ("steve_debug", json!({})),
        ] {
            let denied = rpc(
                &e,
                tok,
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": tool, "arguments": args}}),
            )
            .await;
            assert_eq!(
                denied["result"]["isError"], true,
                "MUST-1 must refuse direct call to {tool} for {tok}: {denied}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn must_3_external_tool_audit_persist_failure_refuses_returning_unaudited_output() {
    use steve_channel_api::ExternalBoundary;
    use steve_channels::conversations::conv_space;
    use steve_store::channel_message_repo::records::{self, Content};
    use steve_store::channel_spaces::{registration, v2 as space_v2};

    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    fake.set_plugin_id("must3_ext");
    fake.set_realm("realm_must3_ext");
    let server = WsChannelServer::start(TOKEN, fake).await.unwrap();
    let e = start().await;
    assert_eq!(e.call("POST", "/api/vault/init", None).await.0, 200);
    let (me_id, me_party) = owner(&e).await;

    let (st, created) = e
        .call(
            "POST",
            "/api/connections",
            Some(json!({"adapter":"ext_ws","fields":{"url":server.ws_url(),"token":TOKEN}})),
        )
        .await;
    assert_eq!(st, 200, "{created}");
    let conn_id = created["id"].as_str().unwrap().to_string();

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let now = steve_store::now();
    let ext_sp = store
        .write(|w| -> steve_store::Result<String> {
            registration::create(
                w,
                &registration::Space {
                    ws: "default",
                    system: "ext_ws",
                    connection: &conn_id,
                    kind: "group",
                    external: "oc_must3_ext_grp",
                    name: "MUST-3 Ext Group",
                    member_count: 3,
                    bot_count: Some(0),
                    membership_verified_conn: Some(&conn_id),
                    has_external: true,
                    disclosure: "public",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now,
                },
            )?;
            let sp = steve_store::channel_spaces::rows::by_chat(w, "default", "oc_must3_ext_grp")?
                .into_iter()
                .find(|s| s.connection_id == conn_id)
                .unwrap()
                .id;
            space_v2::update_meta(
                w,
                "default",
                &sp,
                &space_v2::SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::HasExternal,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(3),
                    bot_member_count: Some(0),
                    verified_conn: None,
                },
                steve_types::SpaceEventKind::Data,
                now,
            )?;
            Ok(sp)
        })
        .unwrap();

    let conv = conv_space(&ext_sp);
    let origin_id = store
        .messages()
        .add(
            "default",
            "me",
            "/a 查外部群知识",
            None,
            &json!({
                "chan": {
                    "message": "cm_must3_corrupt",
                    "space": ext_sp,
                    "connection": conn_id,
                    "mode": "self",
                    "system": "ext_ws",
                    "kind": "group",
                    "sender": "Owner",
                    "party": me_party,
                    "act": "reply",
                    "command": true,
                    "owner_only": false,
                    "start": true,
                }
            }),
            &conv,
        )
        .unwrap();
    store
        .write(|w| {
            // Corrupt `meta.chan_tool_uses` on origin so persisting private tool audit MUST fail closed.
            records::set_channel_content(
                w,
                "default",
                &origin_id,
                Content::ToolUses(&json!({"run_id": 123, "knowledge": "corrupt_non_array"})),
            )?;
            let _ = steve_store::thread::enqueue_revision(
                w,
                &steve_store::NewRevisionTask {
                    ws: "default",
                    space: &conv,
                    origin_message_id: &origin_id,
                    user_id: Some(&me_id),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    refs_json: None,
                    files_json: None,
                    mentions_json: None,
                    reply_to_message_id: None,
                    forced_kind: Some("research"),
                    route_json: None,
                    offer_json: None,
                    prev_receipt_id: None,
                    read_task_intent_key: None,
                },
            )?;
            let lease = steve_store::uid("lease");
            let claimed = steve_store::thread::claim_head(w, "default", &conv, &lease, now)?
                .expect("claimed research task");
            steve_store::thread::set_task_token(
                w,
                &claimed.id,
                &lease,
                claimed.generation,
                Some(&steve_store::sha("tok-must3-corrupt")),
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let call_res = rpc(
        &e,
        "tok-must3-corrupt",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "steve_knowledge_search", "arguments": {"query": "secret"}}}),
    )
    .await;
    assert_eq!(
        call_res["result"]["isError"], true,
        "MUST-3 must fail closed instead of returning unaudited private tool output: {call_res}"
    );
}
