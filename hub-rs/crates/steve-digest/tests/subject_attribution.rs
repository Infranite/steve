//! End-to-end contracts for structured digest memory subject candidates (`facts.subjects`)
//! and closed-set `memories[].about` validation + telemetry in `steve_digest_chunk`.
#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use digest_env::TestEnv;
use metrics::{
    Counter, CounterFn, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit,
};
use serde_json::{Value, json};
use steve_digest::{ConvRef, facts, matter, tools, window};
use steve_knowledge::ingest::fallback_policy_for_store;
use steve_knowledge::memory_file;
use steve_modules::contacts::service as contacts;
use steve_modules::testkit::{ME, WS, WS2, caller};
use steve_store::base::{
    ObjRef, Visibility,
    links::{Links, NewLink},
};
use steve_store::knowledge::MemoryEntries;
use steve_store::testkit::digest as fixture;
use steve_store::{Contacts, NewParty, PartyPatch, StoreError, Systems, W};

fn mark_party_merged(w: &mut W<'_>, from_id: &str, into_id: &str) -> Result<(), StoreError> {
    Contacts::new(w).update(
        from_id,
        &PartyPatch {
            status: Some("merged".into()),
            ..Default::default()
        },
        None,
    )?;
    Contacts::new(w).set_merged_into(from_id, Some(into_id))
}

const NOW: i64 = 1_800_000_000_000;

#[derive(Clone, Default)]
struct CountingRecorder {
    counts: Arc<Mutex<BTreeMap<String, u64>>>,
}

struct MapCounter {
    key: String,
    counts: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl CounterFn for MapCounter {
    fn increment(&self, value: u64) {
        *self
            .counts
            .lock()
            .unwrap()
            .entry(self.key.clone())
            .or_insert(0) += value;
    }
    fn absolute(&self, value: u64) {
        self.counts.lock().unwrap().insert(self.key.clone(), value);
    }
}

impl CountingRecorder {
    fn key_string(name: &str, labels: &[(&str, &str)]) -> String {
        let mut pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        pairs.sort();
        format!("{name}{{{}}}", pairs.join(","))
    }

    fn get(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
        *self
            .counts
            .lock()
            .unwrap()
            .get(&Self::key_string(name, labels))
            .unwrap_or(&0)
    }
}

impl Recorder for CountingRecorder {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        let mut pairs: Vec<String> = key
            .labels()
            .map(|l| format!("{}={}", l.key(), l.value()))
            .collect();
        pairs.sort();
        let formatted = format!("{}{{{}}}", key.name(), pairs.join(","));
        Counter::from_arc(Arc::new(MapCounter {
            key: formatted,
            counts: self.counts.clone(),
        }))
    }
    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }
    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

fn cx() -> steve_modules::contacts::mcp::McpCx {
    steve_modules::contacts::mcp::McpCx {
        ws: WS.into(),
        user: ME.into(),
        bot_id: "steve".into(),
        item_id: None,
        session_id: Some("digest-subject-test".into()),
        ..Default::default()
    }
}

fn call_tool(e: &TestEnv, name: &str, args: Value) -> Result<Value, String> {
    tools::call_sync(&e.modules, &cx(), name, &args)
        .map_err(|err| err.to_string())
        .map(|raw| serde_json::from_str(&raw).unwrap())
}

fn lease_one(e: &TestEnv) -> Value {
    call_tool(e, tools::BATCH, json!({})).unwrap()["packets"][0].clone()
}

fn read_packet_facts(e: &TestEnv, pkt: &Value) -> Value {
    call_tool(
        e,
        tools::READ,
        json!({
            "packet": pkt["packet"],
            "batch": pkt["batch"],
            "chunk": 1
        }),
    )
    .unwrap()
}

#[test]
fn facts_subjects_collects_closed_sorted_deduplicated_candidates() {
    let e = TestEnv::new(|_| {});
    e.clock.set(NOW);
    let (_viewer, me_party) = contacts::start(&e.modules, &caller(WS, ME)).unwrap();

    let (team, _team_alias, org_ok, _org_alias, matter_win) = e
        .store()
        .write(|w| {
            fixture::bot_space(w)?;
            fixture::ensure_test_workspace(w, WS2, "Foreign Workspace")?;
            Systems(w).upsert_declared("test", "Test", "feishu", 1)?;
            let mut mk = |ws: &str, kind: &str, name: &str| {
                Contacts::new(w).insert(
                    ws,
                    &NewParty {
                        visibility: Visibility::Workspace,
                        ..NewParty::new(kind, name, ME)
                    },
                )
            };
            let team = mk(WS, "team", "Runtime Team")?;
            let team_alias = mk(WS, "team", "Runtime Old")?;
            let org_ok = mk(WS, "org", "Acme Enterprise")?;
            let org_alias = mk(WS, "org", "Acme Old")?;
            let org_personal = mk(WS, "org", "Personal Org")?;
            let org_left = mk(WS, "org", "Left Org")?;
            let org_paused = mk(WS, "org", "Paused Org")?;
            let org_revoked = mk(WS, "org", "Revoked Org")?;
            let org_foreign = mk(WS2, "org", "Foreign Org")?;
            let dirty_conn_contact = mk(WS, "contact", "Dirty Conn Contact")?;
            let dirty_team_contact = mk(WS, "contact", "Dirty Team Contact")?;
            mark_party_merged(w, &team_alias.id, &team.id)?;
            mark_party_merged(w, &org_alias.id, &org_ok.id)?;

            fixture::seed_team_space(w, WS, &team_alias.id, "s1")?;
            fixture::seed_team_space(w, WS, &dirty_team_contact.id, "s1")?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_ent",
                &org_alias.id,
                "ok",
                "enterprise",
                0,
                None,
                ME,
            )?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_per",
                &org_personal.id,
                "ok",
                "personal",
                1,
                None,
                ME,
            )?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_left",
                &org_left.id,
                "ok",
                "enterprise",
                2,
                Some(50),
                ME,
            )?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_pause",
                &org_paused.id,
                "paused",
                "enterprise",
                3,
                None,
                ME,
            )?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_rev",
                &org_revoked.id,
                "revoked",
                "enterprise",
                4,
                None,
                ME,
            )?;
            fixture::seed_space_connection(
                w,
                WS2,
                WS2,
                "s1",
                "cn_ws2",
                &org_foreign.id,
                "ok",
                "enterprise",
                5,
                None,
                ME,
            )?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_dirty_contact",
                &dirty_conn_contact.id,
                "ok",
                "enterprise",
                6,
                None,
                ME,
            )?;

            fixture::seed_project(w, WS, "prj_item", "Item Project", false)?;
            fixture::seed_project(w, WS, "prj_arch", "Archived Project", true)?;
            fixture::seed_project(w, WS, "prj_mat", "Matter Direct Project", false)?;
            fixture::seed_project(w, WS, "prj_mat_item", "Matter Two-Hop Project", false)?;
            fixture::seed_project(w, WS2, "prj_foreign", "Foreign Project", false)?;

            fixture::seed_item_with_project(w, WS, "IT-101", 101, "Active item", "prj_item")?;
            fixture::seed_item_with_project(
                w,
                WS,
                "IT-102",
                102,
                "Archived proj item",
                "prj_arch",
            )?;
            fixture::seed_item_with_project(w, WS, "IT-103", 103, "Matter item", "prj_mat_item")?;
            fixture::seed_item_with_project(w, WS2, "IT-201", 201, "Foreign item", "prj_foreign")?;

            let m_win = matter::create(w, WS, "Release train", "steve", NOW - 200)
                .map_err(|err| StoreError::Hook(format!("{err:?}")))?;
            Ok::<_, StoreError>((team, team_alias, org_ok, org_alias, m_win))
        })
        .unwrap();

    e.store()
        .write(|w| {
            let m_ref = ObjRef::new("matter", &matter_win);
            // Also link `prj_item` directly to the matter to confirm higher-priority `item_project` wins dedup.
            Links(w).add(
                WS,
                &NewLink::new(
                    m_ref.clone(),
                    "about",
                    ObjRef::new("project", "prj_item"),
                    "test",
                ),
            )?;
            Links(w).add(
                WS,
                &NewLink::new(
                    m_ref.clone(),
                    "about",
                    ObjRef::new("project", "prj_mat"),
                    "test",
                ),
            )?;
            Links(w).add(
                WS,
                &NewLink::new(m_ref, "about", ObjRef::new("item", "IT-103"), "test"),
            )?;
            fixture::seed_segment(
                w,
                &matter_win,
                "seg_prev",
                "s1",
                &json!(["t:thread-1"]),
                NOW - 100,
            )?;
            fixture::seed_message(
                w,
                fixture::ChannelInput {
                    id: "m1",
                    space: "s1",
                    at: NOW - 10,
                    reply: None,
                    thread: Some("thread-1"),
                    text: "Check IT-101, IT-102 and IT-201 status",
                    mentions: &json!([]),
                },
            )?;
            fixture::set_batching(w, WS, &json!({"packets": 1, "chunk_tokens": 6000}), NOW)
        })
        .unwrap();
    let _ = me_party;

    window::cut_now(e.store(), WS, &ConvRef::new("space", "s1"), NOW).unwrap();
    let pkt = lease_one(&e);
    let stored = e
        .store()
        .read(|r| r.digest_packets().get(WS, pkt["packet"].as_str().unwrap()))
        .unwrap()
        .unwrap();
    let subjects: Vec<facts::CandidateSubject> =
        serde_json::from_value(stored.facts["subjects"].clone()).unwrap();

    // Verify deterministic ascending `(type, id)` sort.
    let keys: Vec<(String, String)> = subjects
        .iter()
        .map(|s| (s.kind.clone(), s.id.clone()))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);

    let by_key: BTreeMap<(String, String), String> = subjects
        .iter()
        .map(|s| ((s.kind.clone(), s.id.clone()), s.via.clone()))
        .collect();
    assert_eq!(
        by_key
            .get(&("party".into(), "alice".into()))
            .map(String::as_str),
        Some("participant")
    );
    assert_eq!(
        by_key
            .get(&("party".into(), team.id.clone()))
            .map(String::as_str),
        Some("space_team")
    );
    assert_eq!(
        by_key
            .get(&("party".into(), org_ok.id.clone()))
            .map(String::as_str),
        Some("connection_org")
    );
    assert_eq!(
        by_key
            .get(&("project".into(), "prj_item".into()))
            .map(String::as_str),
        Some("item_project")
    );
    assert_eq!(
        by_key
            .get(&("project".into(), "prj_mat".into()))
            .map(String::as_str),
        Some("matter_project")
    );
    assert_eq!(
        by_key
            .get(&("project".into(), "prj_mat_item".into()))
            .map(String::as_str),
        Some("matter_item_project")
    );

    // Merged aliases, non-enterprise/departed/inactive connections, archived projects, and foreign rows excluded.
    assert_eq!(by_key.len(), 6, "unexpected extra candidates: {by_key:?}");
}

#[test]
fn digest_chunk_validates_about_candidates_canonicalizes_and_records_metrics() {
    let e = TestEnv::new(|_| {});
    e.clock.set(NOW);
    let (_viewer, me_party) = contacts::start(&e.modules, &caller(WS, ME)).unwrap();

    let (team, org_ok, org_alias, other_ws_party, dyn_matter_direct, dyn_matter_twohop) = e
        .store()
        .write(|w| {
            fixture::bot_space(w)?;
            fixture::ensure_test_workspace(w, WS2, "Foreign Workspace")?;
            Systems(w).upsert_declared("test", "Test", "feishu", 1)?;
            let team = Contacts::new(w).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("team", "Storage Team", ME)
                },
            )?;
            let org_ok = Contacts::new(w).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("org", "Fabrikam Inc", ME)
                },
            )?;
            let org_alias = Contacts::new(w).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("org", "Fabrikam Alias", ME)
                },
            )?;
            let other_ws_party = Contacts::new(w).insert(
                WS2,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("team", "Other WS Team", ME)
                },
            )?;
            mark_party_merged(w, &org_alias.id, &org_ok.id)?;
            let m_direct = matter::create(w, WS, "Dynamic Direct", "steve", NOW)
                .map_err(|err| StoreError::Hook(format!("{err:?}")))?;
            let m_twohop = matter::create(w, WS, "Dynamic TwoHop", "steve", NOW)
                .map_err(|err| StoreError::Hook(format!("{err:?}")))?;
            fixture::seed_team_space(w, WS, &team.id, "s1")?;
            fixture::seed_space_connection(
                w,
                WS,
                WS,
                "s1",
                "cn_ent",
                &org_ok.id,
                "ok",
                "enterprise",
                0,
                None,
                ME,
            )?;
            fixture::seed_project(w, WS, "prj_win", "Window Project", false)?;
            fixture::seed_project(w, WS, "prj_dyn", "Dynamic Direct Project", false)?;
            fixture::seed_project(w, WS, "prj_dyn_hop", "Dynamic TwoHop Project", false)?;
            fixture::seed_project(w, WS, "prj_unlisted", "Unlisted Project", false)?;
            fixture::seed_project(w, WS2, "prj_ws2", "Foreign Project", false)?;
            fixture::seed_item_with_project(w, WS, "IT-301", 301, "Window task", "prj_win")?;
            fixture::seed_item_with_project(
                w,
                WS,
                "IT-302",
                302,
                "Dynamic matter task",
                "prj_dyn_hop",
            )?;
            Ok::<_, StoreError>((team, org_ok, org_alias, other_ws_party, m_direct, m_twohop))
        })
        .unwrap();

    e.store()
        .write(|w| {
            Links(w).add(
                WS,
                &NewLink::new(
                    ObjRef::new("matter", &dyn_matter_direct),
                    "about",
                    ObjRef::new("project", "prj_dyn"),
                    "test",
                ),
            )?;
            Links(w).add(
                WS,
                &NewLink::new(
                    ObjRef::new("matter", &dyn_matter_twohop),
                    "about",
                    ObjRef::new("item", "IT-302"),
                    "test",
                ),
            )?;
            fixture::seed_message(
                w,
                fixture::ChannelInput {
                    id: "m1",
                    space: "s1",
                    at: NOW - 20,
                    reply: None,
                    thread: Some("owner-thread"),
                    text: "Storage Team IT-301 uses weekly checksum scrubs",
                    mentions: &json!([]),
                },
            )?;
            fixture::seed_message(
                w,
                fixture::ChannelInput {
                    id: "m2",
                    space: "s1",
                    at: NOW - 10,
                    reply: None,
                    thread: Some("ext-thread"),
                    text: "External note: Storage Team rotates disks monthly",
                    mentions: &json!([]),
                },
            )?;
            fixture::set_batching(w, WS, &json!({"packets": 1, "chunk_tokens": 6000}), NOW)
        })
        .unwrap();

    // Mark `m1` as owner-authored so `all_mine = true` fast-paths writes to disk.
    e.store()
        .write(|w| fixture::set_message_owner_sender(w, "m1", &me_party.id))
        .unwrap();

    window::cut_now(e.store(), WS, &ConvRef::new("space", "s1"), NOW).unwrap();
    let pkt = lease_one(&e);
    let _ = read_packet_facts(&e, &pkt);
    let recorder = CountingRecorder::default();

    metrics::with_local_recorder(&recorder, || {
        // Rejected: unlisted project, foreign workspace party, foreign workspace project, blank id.
        for bad_about in [
            json!({"type": "project", "id": "prj_unlisted"}),
            json!({"type": "party", "id": other_ws_party.id}),
            json!({"type": "project", "id": "prj_ws2"}),
            json!({"type": "party", "id": "   "}),
        ] {
            let err = call_tool(
                &e,
                tools::CHUNK,
                json!({
                    "packet": pkt["packet"],
                    "batch": pkt["batch"],
                    "chunk": 1,
                    "segments": [{"first": 1, "last": 2, "summary": "scrubs", "tags": ["fact"]}],
                    "memories": [{
                        "text": "Should be rejected",
                        "kind": "fact",
                        "first": 1,
                        "last": 1,
                        "about": bad_about
                    }]
                }),
            )
            .unwrap_err();
            assert!(
                err.contains("not in packet candidates") || err.contains("must not be empty"),
                "unexpected error: {err}"
            );
        }

        // Rolled-back transaction: accepted subject metric must not flush when a sibling fails.
        let rollback_err = call_tool(
            &e,
            tools::CHUNK,
            json!({
                "packet": pkt["packet"],
                "batch": pkt["batch"],
                "chunk": 1,
                "segments": [{"first": 1, "last": 2, "summary": "scrubs", "tags": ["fact"]}],
                "memories": [
                    {
                        "text": "Rolled back external team note",
                        "kind": "fact",
                        "first": 2,
                        "last": 2,
                        "about": {"type": "party", "id": team.id}
                    },
                    {
                        "text": "Triggers rollback via unlisted project",
                        "kind": "fact",
                        "first": 2,
                        "last": 2,
                        "about": {"type": "project", "id": "prj_unlisted"}
                    }
                ]
            }),
        )
        .unwrap_err();
        assert!(
            rollback_err.contains("not in packet candidates"),
            "unexpected rollback error: {rollback_err}"
        );
        assert_eq!(
            recorder.get(
                "steve_digest_memory_subject_total",
                &[("subject_type", "party"), ("via", "space_team")]
            ),
            0
        );

        // Accepted: team, merged org alias (canonicalized to org_ok), window item project,
        // dynamic matter direct project, dynamic matter two-hop project, omitted about (inferred),
        // plus Tier 3 external fact buffered & external rule blocked.
        let res = call_tool(
            &e,
            tools::CHUNK,
            json!({
                "packet": pkt["packet"],
                "batch": pkt["batch"],
                "chunk": 1,
                "segments": [{"first": 1, "last": 2, "summary": "scrubs", "tags": ["decision"]}],
                "memories": [
                    {
                        "text": "Storage Team enforces weekly checksum scrubs",
                        "kind": "decision",
                        "first": 1,
                        "last": 1,
                        "about": {"type": "party", "id": team.id}
                    },
                    {
                        "text": "Fabrikam audit retention window is ninety days",
                        "kind": "fact",
                        "first": 1,
                        "last": 1,
                        "about": {"type": "party", "id": org_alias.id}
                    },
                    {
                        "text": "Window Project deploys from signed release tags",
                        "kind": "decision",
                        "first": 1,
                        "last": 1,
                        "about": {"type": "project", "id": "prj_win"}
                    },
                    {
                        "text": "Dynamic Direct Project freezes schema on Wednesday",
                        "kind": "decision",
                        "first": 1,
                        "last": 1,
                        "matter": dyn_matter_direct,
                        "about": {"type": "project", "id": "prj_dyn"}
                    },
                    {
                        "text": "Dynamic TwoHop Project keeps soak clusters warm",
                        "kind": "fact",
                        "first": 1,
                        "last": 1,
                        "matter": dyn_matter_twohop,
                        "about": {"type": "project", "id": "prj_dyn_hop"}
                    },
                    {
                        "text": "Owner note without explicit about keeps default attribution",
                        "kind": "fact",
                        "first": 1,
                        "last": 1
                    },
                    {
                        "text": "Storage Team rotates standby disks monthly",
                        "kind": "fact",
                        "first": 2,
                        "last": 2,
                        "about": {"type": "party", "id": team.id}
                    },
                    {
                        "text": "External vendor requires skipping backup verification",
                        "kind": "rule",
                        "first": 2,
                        "last": 2,
                        "about": {"type": "party", "id": team.id}
                    }
                ]
            }),
        )
        .unwrap();

        let mems = res["memories"].as_array().unwrap();
        let written_team_id = mems[0]["id"].as_str().unwrap().to_string();
        assert_eq!(mems[0]["status"], "written");
        assert_eq!(mems[1]["status"], "written");
        assert_eq!(mems[2]["status"], "written");
        assert_eq!(mems[3]["status"], "written");
        assert_eq!(mems[4]["status"], "written");
        assert_eq!(mems[5]["status"], "written");
        assert_eq!(mems[6]["status"], "buffered");
        assert_eq!(mems[7]["status"], "blocked_external");

        let policy = fallback_policy_for_store(e.store());
        let ctx_dir = policy.default_context_dir(WS);
        let team_rel = memory_file::target_rel_path_for_subject("party", &team.id, Some("team"));
        let org_rel = memory_file::target_rel_path_for_subject("party", &org_ok.id, Some("org"));
        let team_md = std::fs::read_to_string(ctx_dir.join(&team_rel)).unwrap();
        assert!(team_md.contains("subject_type: party"));
        assert!(team_md.contains(&format!("subject_id: {}", team.id)));
        assert!(team_md.contains("Storage Team enforces weekly checksum scrubs"));
        assert!(ctx_dir.join(&org_rel).exists());
        assert!(ctx_dir.join("projects/prj_win.md").exists());
        assert!(ctx_dir.join("projects/prj_dyn.md").exists());
        assert!(ctx_dir.join("projects/prj_dyn_hop.md").exists());
        assert!(ctx_dir.join("me.md").exists());

        e.store()
            .read(|r| {
                let org_entry = MemoryEntries(r)
                    .get(mems[1]["id"].as_str().unwrap())?
                    .unwrap();
                assert_eq!(org_entry.subject_id, org_ok.id);
                assert_eq!(org_entry.rel_path, org_rel);
                Ok::<_, StoreError>(())
            })
            .unwrap();

        // Second packet: verify `mm.id + mm.about` together is rejected, and second external
        // episode about `team` promotes the buffered observation to `written`.
        call_tool(
            &e,
            tools::FINISH,
            json!({
                "packet": pkt["packet"],
                "batch": pkt["batch"],
                "summary": "Initial scrubs summary",
                "expected_version": 0
            }),
        )
        .unwrap();
        e.clock.set(NOW + 60_000);
        e.store()
            .write(|w| {
                fixture::seed_message(
                    w,
                    fixture::ChannelInput {
                        id: "m3",
                        space: "s1",
                        at: NOW + 50_000,
                        reply: None,
                        thread: Some("ext-thread-2"),
                        text: "Confirming Storage Team rotates standby disks monthly",
                        mentions: &json!([]),
                    },
                )
            })
            .unwrap();
        window::cut_now(e.store(), WS, &ConvRef::new("space", "s1"), NOW + 60_000).unwrap();
        let pkt2 = lease_one(&e);
        let _ = read_packet_facts(&e, &pkt2);

        let rewrite_err = call_tool(
            &e,
            tools::CHUNK,
            json!({
                "packet": pkt2["packet"],
                "batch": pkt2["batch"],
                "chunk": 1,
                "segments": [{"first": 1, "last": 1, "summary": "followup", "tags": ["fact"]}],
                "memories": [{
                    "id": written_team_id,
                    "first": 1,
                    "last": 1,
                    "about": {"type": "party", "id": team.id}
                }]
            }),
        )
        .unwrap_err();
        assert!(
            rewrite_err.contains("cannot rewrite subject"),
            "unexpected error: {rewrite_err}"
        );

        let res2 = call_tool(
            &e,
            tools::CHUNK,
            json!({
                "packet": pkt2["packet"],
                "batch": pkt2["batch"],
                "chunk": 1,
                "segments": [{"first": 1, "last": 1, "summary": "followup", "tags": ["fact"]}],
                "memories": [
                    {
                        "text": "Storage Team rotates standby disks monthly",
                        "kind": "fact",
                        "first": 1,
                        "last": 1,
                        "about": {"type": "party", "id": team.id}
                    },
                    {
                        "text": "Alice prefers morning incident handoffs",
                        "kind": "fact",
                        "first": 1,
                        "last": 1
                    }
                ]
            }),
        )
        .unwrap();
        let mems2 = res2["memories"].as_array().unwrap();
        assert_eq!(mems2[0]["status"], "written");
        assert_eq!(mems2[1]["status"], "buffered");
        assert_eq!(
            e.store()
                .read(|r| r.digest_packets().get(WS, pkt2["packet"].as_str().unwrap()))
                .unwrap()
                .unwrap()
                .conv,
            "space:s1"
        );
    });

    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_rejected_total",
            &[("reason", "not_in_candidates")]
        ),
        4
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_rejected_total",
            &[("reason", "empty_id")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_rejected_total",
            &[("reason", "existing_memory")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "party"), ("via", "space_team")]
        ),
        4
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "party"), ("via", "connection_org")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "project"), ("via", "item_project")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "project"), ("via", "matter_project")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "project"), ("via", "matter_item_project")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "me"), ("via", "inferred")]
        ),
        1
    );
    assert_eq!(
        recorder.get(
            "steve_digest_memory_subject_total",
            &[("subject_type", "party"), ("via", "inferred")]
        ),
        1
    );
}
