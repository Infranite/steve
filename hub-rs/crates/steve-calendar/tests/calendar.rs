//! The calendar read foundation end to end, on synthetic data: the demo source, an ICS subscription
//! served on loopback, an uploaded .ics file, and a scripted source with cursor changes.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use chrono::DateTime;
use serde_json::{Value, json};
use steve_calendar::profile::{
    Attendee, Changes, Person, RemoteCalendar, RemoteEvent, SourceError, SourceErrorKind, When,
};
use steve_calendar::tools;
use steve_modules::accounts::connections::Health;
use steve_modules::contacts::mcp::McpCx;
use steve_modules::testkit::{ME, WS, caller};
use steve_runtime::testkit::eventually_sync;
use support::*;

fn at(s: &str) -> i64 {
    DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
}

fn titles(v: &Value) -> Vec<String> {
    v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap_or("").to_string())
        .collect()
}

fn find<'a>(v: &'a Value, title: &str) -> &'a Value {
    v["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["title"] == title)
        .unwrap_or_else(|| panic!("no {title} in {v}"))
}

fn cal_named<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["calendars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no calendar {name} in {v}"))
}

fn ids_and_versions(h: &H, conn: &str) -> Vec<(String, i64)> {
    let mut versions: Vec<_> = h
        .calendars(conn)
        .iter()
        .flat_map(|c| h.events(&c.id).into_iter().map(|e| (e.id, e.version)))
        .collect();
    versions.sort_unstable();
    versions
}

#[tokio::test(flavor = "multi_thread")]
async fn demo_calendar_mine_and_a_colleagues_free_busy() {
    let h = setup().await;
    // Wednesday morning in the reader's zone (the workspace default, UTC+8)
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    let chen = h.contact("陈默", steve_calendar::sources::DEMO_COLLEAGUE);
    let conn = h.connect("cal_demo", &[("tz", "Asia/Shanghai")]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.source && r.errors.is_empty(), "{r:?}");
    assert_eq!(r.calendars, 2);

    let (s, v) = h.call("GET", "/calendar/sources", None).await;
    assert_eq!(s, 200, "{v}");
    let src = &v[0];
    assert_eq!(src["adapter"], "cal_demo");
    let work = cal_named(src, "示例 · 工作");
    assert_eq!(
        (work["mine"].as_bool(), work["detail"].as_str()),
        (Some(true), Some("full"))
    );
    let coll = cal_named(src, "示例 · 同事");
    // the source names its owner: resolved to the contact, someone else's, times only
    assert_eq!(coll["party_id"], chen);
    assert_eq!(coll["party_name"], "陈默");
    assert_eq!(
        (coll["mine"].as_bool(), coll["detail"].as_str()),
        (Some(false), Some("busy"))
    );
    let coll_id = coll["id"].as_str().unwrap().to_string();
    assert!(
        h.events(&coll_id)
            .iter()
            .all(|e| e.title.is_none() && e.busy_only),
        "only free/busy is kept of someone else's calendar"
    );

    // tomorrow's agenda: the two overlapping meetings are marked, the colleague's blocks are not in it
    let (s, v) = h
        .call("GET", "/calendar/events?from=tomorrow&to=tomorrow", None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["range"]["from"], "2026-11-19 00:00");
    let t = titles(&v);
    assert!(
        t.contains(&"站会".to_string()) && t.contains(&"季度复盘".to_string()),
        "{t:?}"
    );
    let review = find(&v, "季度复盘");
    let design = find(&v, "评审会");
    assert_eq!(review["conflicts_with"], json!([design["id"]]));
    assert_eq!(review["start"], "2026-11-19 14:00");
    assert_eq!(review["meeting_url"], "https://meet.google.com/demo-review");
    assert_eq!(review["attendees"], 3);
    assert!(find(&v, "站会").get("conflicts_with").is_none());
    // the all-day event is on its own date only
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-20&to=2026-11-20",
            None,
        )
        .await;
    let off = find(&v, "团建");
    assert_eq!(
        (
            off["all_day"].as_bool(),
            off["start"].as_str(),
            off["end"].as_str()
        ),
        (Some(true), Some("2026-11-20"), Some("2026-11-20"))
    );
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-21&to=2026-11-21",
            None,
        )
        .await;
    assert!(!titles(&v).contains(&"团建".to_string()));

    // a resync changes nothing: the same ids, the same versions
    let before = ids_and_versions(&h, &conn);
    h.env.clock.advance(10 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!((r.changed, r.deleted), (0, 0), "{r:?}");
    assert_eq!(ids_and_versions(&h, &conn), before);
    // asked for by hand right after: the cache answers
    let (s, v) = h
        .call("POST", &format!("/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["report"]["skipped"], true);

    // free time with the colleague tomorrow: around the stand-up, their 10–12 and 14–15, our 14–15:30
    let (s, v) = h
        .call("POST", "/calendar/find-time", Some(json!({"people": ["陈默"], "duration_min": 60, "from": "2026-11-19T09:00", "to": "2026-11-19"})))
        .await;
    assert_eq!(s, 200, "{v}");
    let starts: Vec<&str> = v["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["start"].as_str().unwrap())
        .collect();
    assert_eq!(
        starts,
        ["2026-11-19 12:00", "2026-11-19 13:00", "2026-11-19 15:30"]
    );
    assert_eq!(v["checked"].as_array().unwrap().len(), 2);
    // someone without a calendar is named, not counted
    let lin = h.contact("林舟", "lin@partner.example");
    let (_, v) = h
        .call("POST", "/calendar/find-time", Some(json!({"people": [lin], "duration_min": 30, "from": "2026-11-19T09:00", "to": "2026-11-19"})))
        .await;
    assert_eq!(v["unknown"][0]["name"], "林舟", "{v}");
    assert_eq!(v["slots"][0]["start"], "2026-11-19 09:00");

    let (_, v) = h
        .call(
            "GET",
            &format!("/calendar/freebusy?party={chen}&from=2026-11-19&to=2026-11-19"),
            None,
        )
        .await;
    assert_eq!(v["known"], true);
    assert_eq!(v["busy"].as_array().unwrap().len(), 2, "{v}");
}

fn vcal(events: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Team calendar\r\nX-WR-TIMEZONE:Asia/Shanghai\r\n{events}END:VCALENDAR\r\n"
    )
}

const PLAN: &str = "BEGIN:VEVENT\r\nUID:plan-1\r\nSUMMARY:Planning\r\nDESCRIPTION:Agenda first\r\nLOCATION:Room 1\r\nDTSTART;TZID=Asia/Shanghai:20261120T100000\r\nDTEND;TZID=Asia/Shanghai:20261120T110000\r\nEND:VEVENT\r\n";
const WEEKLY: &str = "BEGIN:VEVENT\r\nUID:weekly-1\r\nSUMMARY:Weekly sync\r\nDTSTART;TZID=Asia/Shanghai:20261116T160000\r\nDURATION:PT30M\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\nEND:VEVENT\r\n";

#[tokio::test(flavor = "multi_thread")]
async fn ics_subscription_versions_deletes_and_keeps_its_cache_on_failure() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    let srv = IcsServer::start(&vcal(&format!("{PLAN}{WEEKLY}"))).await;
    // an address that is no calendar is refused when connecting
    srv.set(200, "not a calendar");
    let f: std::collections::BTreeMap<String, zeroize::Zeroizing<String>> =
        [("url".to_string(), zeroize::Zeroizing::new(srv.url.clone()))].into();
    assert!(h.conns.create(&me(), "ics", &f, json!({})).await.is_err());
    srv.set(200, &vcal(&format!("{PLAN}{WEEKLY}")));
    let conn = h.connect("ics", &[("url", srv.url.as_str())]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-16&to=2026-12-31",
            None,
        )
        .await;
    assert_eq!(
        titles(&v).iter().filter(|t| *t == "Weekly sync").count(),
        4,
        "{v}"
    );
    let plan = find(&v, "Planning");
    assert_eq!(plan["start"], "2026-11-20 10:00");
    assert_eq!(plan["calendar"]["name"], "Team calendar");
    let id = plan["id"].as_str().unwrap().to_string();
    let version = |h: &H| h.event(&id).unwrap().version;

    // a new description: not a change that matters
    srv.set(
        200,
        &vcal(&format!(
            "{}{WEEKLY}",
            PLAN.replace("Agenda first", "Agenda, then notes")
        )),
    );
    h.env.clock.advance(6 * 60_000);
    h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(version(&h), 1);
    let excerpt = h.event(&id).unwrap().excerpt.unwrap();
    assert_eq!(excerpt, "Agenda, then notes");
    // a new time: version 2, the same id
    srv.set(
        200,
        &vcal(&format!(
            "{}{WEEKLY}",
            PLAN.replace("T100000", "T140000")
                .replace("T110000", "T150000")
        )),
    );
    h.env.clock.advance(6 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(r.changed, 1, "{r:?}");
    assert_eq!(version(&h), 2);
    // the source fails: that calendar says so, its cache stays
    srv.set(500, "boom");
    h.env.clock.advance(6 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(r.errors.len(), 1, "{r:?}");
    let (_, v) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(v["calendars"][0]["sync_state"], "error", "{v}");
    assert!(v["calendars"][0]["synced_at"].is_i64());
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-20&to=2026-11-20",
            None,
        )
        .await;
    assert_eq!(find(&v, "Planning")["start"], "2026-11-20 14:00");
    // back, without the planning meeting: it is deleted, the row stays for links
    srv.set(200, &vcal(WEEKLY));
    h.env.clock.advance(6 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(r.deleted, 1, "{r:?}");
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-20&to=2026-11-20",
            None,
        )
        .await;
    assert!(!titles(&v).contains(&"Planning".to_string()));
    let (s, v) = h.call("GET", &format!("/calendar/events/{id}"), None).await;
    assert_eq!((s, v["deleted"].as_bool()), (200, Some(true)), "{v}");
    let (_, v) = h.call("GET", "/calendar/search?q=weekly", None).await;
    assert_eq!(titles(&v).len(), 4, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ics_file_upload_and_only_the_owner_reads() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    let conn = h.connect("ics", &[("name", "Holidays")]).await;
    let (s, v) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["ics"]["subscribed"], false);
    assert_eq!(v["calendars"], json!([]));
    let (s, _) = h
        .call(
            "PUT",
            &format!("/calendar/sources/{conn}/ics"),
            Some(json!({"text": "hello"})),
        )
        .await;
    assert_eq!(s, 400);
    let body = vcal(
        "BEGIN:VEVENT\r\nUID:h1\r\nSUMMARY:Day off\r\nDTSTART;VALUE=DATE:20261123\r\nDTEND;VALUE=DATE:20261125\r\nEND:VEVENT\r\n",
    );
    let (s, v) = h
        .call(
            "PUT",
            &format!("/calendar/sources/{conn}/ics"),
            Some(json!({"name": "holidays.ics", "text": body})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["ics"]["file"], "holidays.ics");
    assert_eq!(v["calendars"][0]["name"], "Holidays");
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-24&to=2026-11-24",
            None,
        )
        .await;
    let off = find(&v, "Day off");
    assert_eq!(
        (off["start"].as_str(), off["end"].as_str()),
        (Some("2026-11-23"), Some("2026-11-24"))
    );
    // another member sees none of it
    let other = caller(WS, "usr_other");
    let (s, _) = h
        .call_as(&other, "GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(s, 404);
    let (_, v) = h
        .call_as(
            &other,
            "GET",
            "/calendar/events?from=2026-11-24&to=2026-11-24",
            None,
        )
        .await;
    assert_eq!(v["events"], json!([]));
    let cal = v["calendars"].clone();
    assert_eq!(cal, json!([]));
    let id = off["id"].as_str().unwrap();
    let (s, _) = h
        .call_as(&other, "GET", &format!("/calendar/events/{id}"), None)
        .await;
    assert_eq!(s, 404);
    // turning a source's cal.read off makes it no source
    let (s, _) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{}", "cal_nope"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(s, 404);
}

fn ev(id: &str, uid: &str, start: &str, mins: i64, title: &str) -> RemoteEvent {
    let s = at(start);
    RemoteEvent {
        id: id.into(),
        ical_uid: Some(uid.into()),
        title: Some(title.into()),
        start: When::at(s),
        end: When::at(s + mins * 60_000),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_changes_one_meeting_in_two_calendars_settings_and_tools() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    let ada = h.contact("Ada", "ada@example.com");
    *h.script.calendars.lock().unwrap() = vec![
        RemoteCalendar {
            id: "work".into(),
            name: "Work".into(),
            role: Some("owner".into()),
            ..Default::default()
        },
        RemoteCalendar {
            id: "inv".into(),
            name: "Invites".into(),
            role: Some("reader".into()),
            ..Default::default()
        },
    ];
    let mut shared = ev(
        "w-1",
        "u1",
        "2026-11-19T10:00:00+08:00",
        60,
        "Design review",
    );
    shared.can_modify = true;
    shared.organizer = Some(Person {
        email: Some("ada@example.com".into()),
        ..Default::default()
    });
    shared.attendees = vec![
        Attendee {
            who: Person {
                me: true,
                ..Default::default()
            },
            rsvp: Some("accepted".into()),
            ..Default::default()
        },
        Attendee {
            who: Person {
                email: Some("ADA@example.com".into()),
                name: Some("Ada".into()),
                ..Default::default()
            },
            organizer: true,
            ..Default::default()
        },
    ];
    let mut invite = ev(
        "i-9",
        "u1",
        "2026-11-19T10:00:00+08:00",
        60,
        "Design review",
    );
    invite.description = Some("Join https://acme.zoom.us/j/42 please".into());
    // calendars are synced by name: Invites, then Work
    *h.script.changes.lock().unwrap() = vec![
        Changes {
            events: vec![invite.clone()],
            cursor: Some("inv-1".into()),
            ..Default::default()
        },
        Changes {
            events: vec![
                shared.clone(),
                ev("w-2", "u2", "2026-11-19T15:00:00+08:00", 30, "Focus"),
            ],
            cursor: Some("work-1".into()),
            ..Default::default()
        },
    ];
    let conn = h.connect("cal_script", &[]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    let cached_zones: Vec<_> = h
        .calendars(&conn)
        .into_iter()
        .map(|c| c.tz.unwrap())
        .collect();
    assert_eq!(cached_zones, vec!["Asia/Shanghai"; 2]);
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(
        titles(&v),
        ["Design review", "Focus"],
        "one meeting, shown once: {v}"
    );
    let review = find(&v, "Design review");
    assert_eq!(
        review["calendar"]["name"], "Work",
        "the one the owner may change"
    );
    assert_eq!(review["also_in"], json!(["Invites"]));
    assert_eq!(review["organizer"]["party_id"], ada);
    assert_eq!(review["my_rsvp"], "accepted");
    let meeting = review["meeting_id"].as_str().unwrap().to_string();
    let (s, one) = h
        .call("GET", &format!("/calendar/events/{meeting}"), None)
        .await;
    assert_eq!(s, 200, "{one}");
    assert_eq!(one["attendees"][1]["party_id"], ada);
    assert_eq!(one["attendees"][0]["is_self"], true);

    // the next sync asks with the cursors; a delta deletes one and moves another
    *h.script.changes.lock().unwrap() = vec![
        Changes {
            deleted: vec!["i-9".into()],
            cursor: Some("inv-2".into()),
            ..Default::default()
        },
        Changes {
            events: vec![ev("w-2", "u2", "2026-11-19T16:00:00+08:00", 30, "Focus")],
            cursor: Some("work-2".into()),
            ..Default::default()
        },
    ];
    h.env.clock.advance(6 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!((r.changed, r.deleted), (1, 1), "{r:?}");
    assert_eq!(
        *h.script.cursors.lock().unwrap(),
        [None, None, Some("inv-1".into()), Some("work-1".into())]
    );
    let (_, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert!(find(&v, "Design review").get("also_in").is_none());
    assert_eq!(find(&v, "Focus")["start"], "2026-11-19 16:00");
    assert_eq!(find(&v, "Focus")["version"], 2);
    // the source lost the cursor: everything comes again and replaces the window
    *h.script.changes.lock().unwrap() = vec![
        Changes {
            full: true,
            cursor: Some("inv-3".into()),
            ..Default::default()
        },
        Changes {
            full: true,
            events: vec![shared.clone()],
            cursor: Some("work-3".into()),
            ..Default::default()
        },
    ];
    h.env.clock.advance(6 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(r.deleted, 1, "Focus is gone: {r:?}");

    // the tools read the same cache, as the session's own user
    let cx = McpCx {
        ws: WS.into(),
        user: ME.into(),
        bot_id: "agent".into(),
        item_id: None,
        session_id: Some("s1".into()),
        ..Default::default()
    };
    let out: Value = serde_json::from_str(
        &tools::call(
            &h.cal,
            &cx,
            tools::AGENDA,
            &json!({"from": "2026-11-19", "to": "2026-11-19"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(titles(&out), ["Design review"]);
    assert_eq!(out["range"]["tz"], "Asia/Shanghai");
    let out: Value = serde_json::from_str(
        &tools::call(&h.cal, &cx, tools::SEARCH, &json!({"query": "design"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(titles(&out).len(), 1);
    assert!(
        tools::call(&h.cal, &cx, tools::AGENDA, &json!({"from": "next friday"}))
            .await
            .unwrap_err()
            .contains("看不懂")
    );
    // a live read takes the source's current version and its body
    let mut fresh = shared.clone();
    fresh.location = Some("Room 7".into());
    fresh.description = Some("Bring the numbers".into());
    *h.script.get.lock().unwrap() = Some(fresh);
    let out: Value = serde_json::from_str(
        &tools::call(&h.cal, &cx, tools::GET, &json!({"event": meeting}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out["live"], true, "{out}");
    assert_eq!(
        (out["location"].as_str(), out["description"].as_str()),
        (Some("Room 7"), Some("Bring the numbers"))
    );
    let other = McpCx {
        user: "usr_other".into(),
        ..cx.clone()
    };
    assert!(
        tools::call(&h.cal, &other, tools::GET, &json!({"event": meeting}))
            .await
            .is_err()
    );
    let out: Value = serde_json::from_str(
        &tools::call(
            &h.cal,
            &cx,
            tools::FIND_TIME,
            &json!({"duration_min": 30, "from": "2026-11-19T09:00", "to": "2026-11-19"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(out["slots"][0]["start"], "2026-11-19 09:00", "{out}");

    // the Work calendar is Ada's after all: only its times are kept from now on
    let (_, v) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    let work = cal_named(&v, "Work")["id"].as_str().unwrap().to_string();
    let (s, v) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{work}"),
            Some(json!({"ownership": {"kind": "person", "party_id": ada}})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (
            v["detail"].as_str(),
            v["mine"].as_bool(),
            v["scope"].as_str(),
            v["party_set"].as_bool()
        ),
        (Some("busy"), Some(false), Some("person"), Some(true))
    );
    assert!(h.events(&work).iter().all(|e| e.title.is_none()));
    let (_, v) = h
        .call(
            "GET",
            "/calendar/freebusy?party=Ada&from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(v["busy"].as_array().map(Vec::len), Some(1), "{v}");
    // busy only now: a live read does not fetch details; gone at the source, it is deleted
    let out: Value = serde_json::from_str(
        &tools::call(&h.cal, &cx, tools::GET, &json!({"event": meeting}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (out["live"].as_bool(), out["title"].is_null()),
        (Some(false), true),
        "{out}"
    );
    let (s, _) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{work}"),
            Some(json!({"detail": "loud"})),
        )
        .await;
    assert_eq!(s, 400);
    let (s, _) = h
        .call_as(
            &caller(WS, "usr_other"),
            "PATCH",
            &format!("/calendar/calendars/{work}"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(s, 404);

    // a source that fails marks its calendars and keeps them
    *h.script.fail.lock().unwrap() = Some(SourceError::Transient("down".into()));
    h.env.clock.advance(6 * 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(r.errors.len(), 1);
    let calendars = h.calendars(&conn);
    assert_eq!(calendars.len(), 2);
    assert!(calendars.iter().all(|c| c.sync_state == "error"));
    h.conns.disconnect(&me(), &conn).await.unwrap();
    assert!(h.calendars(&conn).is_empty());
    assert!(calendars.iter().all(|c| h.events(&c.id).is_empty()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_source_is_pulled_whole_again_each_day_so_new_days_come_in() {
    let h = setup().await;
    let t0 = at("2026-11-18T08:00:00+08:00");
    h.env.clock.set(t0);
    *h.script.calendars.lock().unwrap() = vec![RemoteCalendar {
        id: "team".into(),
        name: "Team".into(),
        role: Some("owner".into()),
        ..Default::default()
    }];
    // a daily stand-up that never changes: day k starts 2 h after t0 + k days
    *h.script.all.lock().unwrap() = (0..200)
        .map(|k| {
            let s = t0 + k * DAY + 2 * 3_600_000;
            RemoteEvent {
                id: format!("standup-{k}"),
                series_id: Some("standup".into()),
                title: Some("Stand-up".into()),
                start: When::at(s),
                end: When::at(s + 15 * 60_000),
                ..Default::default()
            }
        })
        .collect();
    let conn = h.connect("cal_script", &[]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    let calendar = h.calendars(&conn).pop().unwrap();
    let cached = |k: i64| {
        h.events(&calendar.id)
            .iter()
            .filter(|e| e.ext_id == format!("standup-{k}"))
            .count()
    };
    assert_eq!(
        (cached(179), cached(180)),
        (1, 0),
        "180 days ahead: day 180 is past the window"
    );

    // within the day the cursor is used and brings nothing
    h.env.clock.advance(6 * 60_000);
    h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(cached(180), 0);

    // a day on, the whole window is pulled again: day 180 entered it without ever changing
    h.env.clock.set(t0 + DAY + 60_000);
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!((cached(0), cached(180), cached(181)), (1, 1, 0));
    h.env.clock.advance(6 * 60_000);
    h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(
        *h.script.cursors.lock().unwrap(),
        [None, Some("all".into()), None, Some("all".into())]
    );
    assert_eq!(
        cached(180),
        1,
        "the delta after it keeps what the full pull brought"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_calendar_zone_change_reloads_cached_all_day_events() {
    let h = setup().await;
    h.env.clock.set(at("2026-03-07T12:00:00Z"));
    h.env
        .store()
        .write(|w| steve_store::TimezoneSettings(w).set_user(ME, Some("America/New_York")))
        .unwrap();
    *h.script.calendars.lock().unwrap() = vec![RemoteCalendar {
        id: "work".into(),
        name: "Work".into(),
        role: Some("owner".into()),
        ..Default::default()
    }];
    let event = RemoteEvent {
        id: "day".into(),
        start: When::day("2026-03-08"),
        end: When::day("2026-03-09"),
        ..Default::default()
    };
    *h.script.changes.lock().unwrap() = (0..2)
        .map(|_| Changes {
            events: vec![event.clone()],
            cursor: Some("v1".into()),
            ..Default::default()
        })
        .collect();
    let conn = h.connect("cal_script", &[]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    h.script.calendars.lock().unwrap()[0].tz = Some("America/Los_Angeles".into());
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(*h.script.cursors.lock().unwrap(), vec![None, None]);
    let calendar = h.calendars(&conn).pop().unwrap();
    let event = h.events(&calendar.id).pop().unwrap();
    assert_eq!(event.start_ms, at("2026-03-08T00:00:00-08:00"));
    assert_eq!(event.end_ms, at("2026-03-09T00:00:00-07:00"));
}

#[tokio::test(flavor = "multi_thread")]
async fn subscribed_calendars_show_full_events_without_blocking_busy_or_conflicts_and_keep_custom_color()
 {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    let bob = h.contact("Bob", "bob@example.com");

    *h.script.calendars.lock().unwrap() = vec![
        RemoteCalendar {
            id: "primary".into(),
            name: "Primary".into(),
            color: Some("#3b82f6".into()),
            kind: Some("primary".into()),
            role: Some("owner".into()),
            owner: Some(Person {
                me: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        RemoteCalendar {
            id: "allhands".into(),
            name: "All-Hands".into(),
            color: Some("#ef4444".into()),
            kind: Some("shared".into()),
            role: Some("reader".into()),
            owner: Some(Person {
                me: false,
                name: Some("All-Hands".into()),
                ext_ref: Some("ext-cal:allhands".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        RemoteCalendar {
            id: "freeze".into(),
            name: "CN Freeze".into(),
            color: Some("#22c55e".into()),
            kind: Some("subscribed".into()),
            role: Some("reader".into()),
            owner: Some(Person {
                me: false,
                name: Some("CN Freeze".into()),
                ext_ref: Some("ext-cal:freeze".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        RemoteCalendar {
            id: "mystery_fb".into(),
            name: "Mystery FreeBusy".into(),
            color: Some("#64748b".into()),
            kind: Some("shared".into()),
            role: Some("free_busy".into()),
            owner: Some(Person {
                me: false,
                name: Some("Mystery".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];

    // Synced in alphabetical order by name: All-Hands, CN Freeze, Mystery FreeBusy, Primary
    let allhands_events = vec![
        ev(
            "ah-1",
            "ah-1",
            "2026-11-19T10:00:00+08:00",
            60,
            "Company All-Hands",
        ),
        ev(
            "ah-2",
            "ah-2",
            "2026-11-19T14:00:00+08:00",
            60,
            "Infra Town Hall",
        ),
    ];
    let freeze_events = vec![RemoteEvent {
        id: "fr-1".into(),
        title: Some("CN S Freeze".into()),
        start: When::day("2026-11-19"),
        end: When::day("2026-11-21"),
        ..Default::default()
    }];
    let mystery_events = vec![ev(
        "fb-1",
        "fb-1",
        "2026-11-19T11:00:00+08:00",
        60,
        "Secret",
    )];
    let primary_events = vec![
        ev("p-1", "p-1", "2026-11-19T10:00:00+08:00", 60, "1:1 Sync"),
        ev("p-2", "p-2", "2026-11-19T16:00:00+08:00", 60, "Arch A"),
        ev("p-3", "p-3", "2026-11-19T16:30:00+08:00", 60, "Arch B"),
    ];
    *h.script.changes.lock().unwrap() = vec![
        Changes {
            events: allhands_events.clone(),
            cursor: Some("ah-c1".into()),
            ..Default::default()
        },
        Changes {
            events: freeze_events.clone(),
            cursor: Some("fr-c1".into()),
            ..Default::default()
        },
        Changes {
            events: mystery_events.clone(),
            cursor: Some("fb-c1".into()),
            ..Default::default()
        },
        Changes {
            events: primary_events.clone(),
            cursor: Some("p-c1".into()),
            ..Default::default()
        },
    ];

    let conn = h.connect("cal_script", &[]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");

    let (s, src) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(s, 200, "{src}");
    let prim = cal_named(&src, "Primary");
    let ah = cal_named(&src, "All-Hands");
    let fr = cal_named(&src, "CN Freeze");
    let fb = cal_named(&src, "Mystery FreeBusy");
    assert_eq!(
        (
            prim["scope"].as_str(),
            prim["mine"].as_bool(),
            prim["detail"].as_str()
        ),
        (Some("mine"), Some(true), Some("full"))
    );
    assert_eq!(
        (
            ah["scope"].as_str(),
            ah["mine"].as_bool(),
            ah["detail"].as_str()
        ),
        (Some("subscribed"), Some(false), Some("full"))
    );
    assert_eq!(
        (
            fr["scope"].as_str(),
            fr["mine"].as_bool(),
            fr["detail"].as_str()
        ),
        (Some("subscribed"), Some(false), Some("full"))
    );
    assert_eq!(
        (
            fb["scope"].as_str(),
            fb["mine"].as_bool(),
            fb["detail"].as_str()
        ),
        (Some("unassigned"), Some(false), Some("busy"))
    );

    // Agenda includes primary + subscribed calendars with full details, excludes unassigned free/busy
    let (s, ag) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(s, 200, "{ag}");
    let ts = titles(&ag);
    assert!(ts.contains(&"1:1 Sync".to_string()), "{ts:?}");
    assert!(ts.contains(&"Company All-Hands".to_string()), "{ts:?}");
    assert!(ts.contains(&"Infra Town Hall".to_string()), "{ts:?}");
    assert!(ts.contains(&"CN S Freeze".to_string()), "{ts:?}");
    assert!(!ts.contains(&"Secret".to_string()), "{ts:?}");
    assert_eq!(ag["calendars"].as_array().unwrap().len(), 3, "{ag}");

    // Event carries calendar scope & color; subscribed overlap does NOT mark personal meeting conflicting
    let one_on_one = find(&ag, "1:1 Sync");
    let ah_ev = find(&ag, "Company All-Hands");
    assert_eq!(one_on_one["calendar"]["scope"], "mine");
    assert_eq!(one_on_one["calendar"]["color"], "#3b82f6");
    assert_eq!(ah_ev["calendar"]["scope"], "subscribed");
    assert_eq!(ah_ev["calendar"]["color"], "#ef4444");
    assert!(
        one_on_one.get("conflicts_with").is_none(),
        "subscribed event must not mark personal meeting as conflicting: {one_on_one}"
    );
    assert!(ah_ev.get("conflicts_with").is_none());
    // Personal overlapping events still detect conflicts
    let arch_a = find(&ag, "Arch A");
    let arch_b = find(&ag, "Arch B");
    assert_eq!(arch_a["conflicts_with"], json!([arch_b["id"]]));

    // Search includes subscribed calendars
    let (_, sr) = h.call("GET", "/calendar/search?q=Town%20Hall", None).await;
    assert_eq!(titles(&sr), ["Infra Town Hall"]);

    // Free/busy & find_time ignore subscribed events (14:00 is free even though Infra Town Hall is at 14:00)
    let (_, my_fb) = h
        .call(
            "GET",
            "/calendar/freebusy?party=me&from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(my_fb["busy"].as_array().unwrap().len(), 2, "{my_fb}");
    let (_, slots) = h
        .call(
            "POST",
            "/calendar/find-time",
            Some(json!({"duration_min": 60, "from": "2026-11-19T14:00", "to": "2026-11-19T15:30"})),
        )
        .await;
    assert_eq!(slots["slots"][0]["start"], "2026-11-19 14:00", "{slots}");

    // Custom color persists across resyncs and rejects invalid CSS strings
    let ah_id = ah["id"].as_str().unwrap().to_string();
    let (s, _) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{ah_id}"),
            Some(json!({"color": "red; background:url(x)"})),
        )
        .await;
    assert_eq!(s, 400);
    let (s, edited) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{ah_id}"),
            Some(json!({"color": "#9333EA"})),
        )
        .await;
    assert_eq!(s, 200, "{edited}");
    assert_eq!(
        (edited["color"].as_str(), edited["color_set"].as_bool()),
        (Some("#9333ea"), Some(true))
    );
    // Resync with source color still #ef4444 keeps custom #9333ea (empty changes preserves cursors/events)
    h.env.clock.advance(6 * 60_000);
    h.cal.sync_connection(WS, &conn, false).await.unwrap();
    let (_, src2) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(cal_named(&src2, "All-Hands")["color"], "#9333ea");

    // Resetting color to null restores source color on sync
    let (s, reset) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{ah_id}"),
            Some(json!({"color": null})),
        )
        .await;
    assert_eq!(s, 200, "{reset}");
    assert_eq!(reset["color_set"], false);
    h.cal.sync_connection(WS, &conn, false).await.unwrap();
    let (_, src3) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(cal_named(&src3, "All-Hands")["color"], "#ef4444");

    // Switching subscribed -> mine counts its events as busy; switching back to subscribed stops blocking
    let (s, promoted) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{ah_id}"),
            Some(json!({"ownership": {"kind": "mine"}})),
        )
        .await;
    assert_eq!(s, 200, "{promoted}");
    assert_eq!(
        (
            promoted["scope"].as_str(),
            promoted["mine"].as_bool(),
            promoted["detail"].as_str()
        ),
        (Some("mine"), Some(true), Some("full"))
    );
    let (_, my_fb2) = h
        .call(
            "GET",
            "/calendar/freebusy?party=me&from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(my_fb2["busy"].as_array().unwrap().len(), 3, "{my_fb2}");

    let (s, demoted) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{ah_id}"),
            Some(json!({"ownership": {"kind": "subscribed"}})),
        )
        .await;
    assert_eq!(s, 200, "{demoted}");
    assert_eq!(
        (
            demoted["scope"].as_str(),
            demoted["mine"].as_bool(),
            demoted["detail"].as_str()
        ),
        (Some("subscribed"), Some(false), Some("full"))
    );
    let (_, my_fb3) = h
        .call(
            "GET",
            "/calendar/freebusy?party=me&from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(my_fb3["busy"].as_array().unwrap().len(), 2, "{my_fb3}");

    // Free/busy-only calendar cannot become subscribed, but can be assigned to a contact
    let fb_id = fb["id"].as_str().unwrap().to_string();
    let (s, _) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{fb_id}"),
            Some(json!({"ownership": {"kind": "subscribed"}})),
        )
        .await;
    assert_eq!(s, 400);
    let (s, bound) = h
        .call(
            "PATCH",
            &format!("/calendar/calendars/{fb_id}"),
            Some(json!({"ownership": {"kind": "person", "party_id": bob}})),
        )
        .await;
    assert_eq!(s, 200, "{bound}");
    assert_eq!(
        (
            bound["scope"].as_str(),
            bound["party_id"].as_str(),
            bound["detail"].as_str()
        ),
        (Some("person"), Some(bob.as_str()), Some("busy"))
    );
    let (_, bob_fb) = h
        .call(
            "GET",
            &format!("/calendar/freebusy?party={bob}&from=2026-11-19&to=2026-11-19"),
            None,
        )
        .await;
    assert_eq!(bob_fb["known"], true);
    assert_eq!(bob_fb["busy"].as_array().unwrap().len(), 1, "{bob_fb}");
}

#[tokio::test(flavor = "multi_thread")]
async fn same_meeting_across_managed_and_subscribed_calendars_dedups_with_mine_as_primary() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));

    *h.script.calendars.lock().unwrap() = vec![
        RemoteCalendar {
            id: "primary".into(),
            name: "Primary".into(),
            kind: Some("primary".into()),
            role: Some("owner".into()),
            owner: Some(Person {
                me: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        RemoteCalendar {
            id: "sub_a".into(),
            name: "Company All-Hands".into(),
            kind: Some("subscribed".into()),
            role: Some("reader".into()),
            ..Default::default()
        },
        RemoteCalendar {
            id: "sub_b".into(),
            name: "Engineering Broadcasts".into(),
            kind: Some("subscribed".into()),
            role: Some("reader".into()),
            ..Default::default()
        },
    ];

    // Same All-Hands appears in Primary (Mine, accepted) AND Sub A (Subscribed, with meeting link);
    // Primary also has an overlapping personal meeting at 10:30 to verify conflicts survive dedup.
    let mut mine_ah = ev(
        "z-mine-ah",
        "uid-allhands",
        "2026-11-19T10:00:00+08:00",
        60,
        "Q4 All-Hands",
    );
    mine_ah.my_rsvp = Some("accepted".into());
    let mine_clash = ev(
        "m-clash",
        "uid-clash",
        "2026-11-19T10:30:00+08:00",
        30,
        "1:1 Check-in",
    );
    let mut sub_a_ah = ev(
        "a-sub-ah",
        "uid-allhands",
        "2026-11-19T10:00:00+08:00",
        60,
        "Q4 All-Hands",
    );
    sub_a_ah.meeting_url = Some("https://meet.google.com/abc-defg-hij".into());
    // Same Town Hall appears in TWO subscribed calendars (Sub A & Sub B)
    let sub_a_town = ev(
        "a-town",
        "uid-townhall",
        "2026-11-19T15:00:00+08:00",
        60,
        "Infra Town Hall",
    );
    let sub_b_town = ev(
        "b-town",
        "uid-townhall",
        "2026-11-19T15:00:00+08:00",
        60,
        "Infra Town Hall",
    );

    *h.script.changes.lock().unwrap() = vec![
        Changes {
            events: vec![sub_b_town],
            cursor: Some("b1".into()),
            ..Default::default()
        },
        Changes {
            events: vec![sub_a_ah, sub_a_town],
            cursor: Some("a1".into()),
            ..Default::default()
        },
        Changes {
            events: vec![mine_ah, mine_clash],
            cursor: Some("p1".into()),
            ..Default::default()
        },
    ];

    let conn = h.connect("cal_script", &[]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");

    let (s, ag) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(s, 200, "{ag}");
    let evs = ag["events"].as_array().unwrap();
    assert_eq!(
        evs.len(),
        3,
        "deduped across Mine+Subscribed and Subscribed+Subscribed: {evs:?}"
    );

    // Q4 All-Hands appears once with Mine as primary, preserving personal RSVP and conflict
    let ah = find(&ag, "Q4 All-Hands");
    assert_eq!(ah["calendar"]["scope"], "mine", "{ah}");
    assert_eq!(ah["calendar"]["name"], "Primary", "{ah}");
    assert_eq!(ah["my_rsvp"], "accepted", "{ah}");
    let ah_also = ah["also_in"].as_array().unwrap();
    assert_eq!(ah_also.len(), 1, "{ah}");
    assert!(
        matches!(
            ah_also[0].as_str(),
            Some("Company All-Hands" | "Engineering Broadcasts")
        ),
        "{ah}"
    );
    let checkin = find(&ag, "1:1 Check-in");
    assert_eq!(
        ah["conflicts_with"],
        json!([checkin["id"]]),
        "Mine primary preserves conflict detection: {ah}"
    );
    assert_eq!(checkin["conflicts_with"], json!([ah["id"]]));

    // Infra Town Hall appears once across the two subscribed calendars, and does not add personal busy
    let town = find(&ag, "Infra Town Hall");
    assert_eq!(town["calendar"]["scope"], "subscribed", "{town}");
    assert_eq!(town["also_in"].as_array().unwrap().len(), 1, "{town}");
    let (_, fb) = h
        .call(
            "GET",
            "/calendar/freebusy?party=me&from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    // Busy merges 10:00-11:00 and 10:30-11:00 into 1 personal block; 15:00 subscribed Town Hall excluded
    assert_eq!(fb["busy"].as_array().unwrap().len(), 1, "{fb}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_day_timed_events_normalize_to_all_day_without_blocking_busy_or_conflicts() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    h.script.calendars.lock().unwrap().push(RemoteCalendar {
        id: "primary".into(),
        name: "Primary".into(),
        kind: Some("primary".into()),
        role: Some("owner".into()),
        tz: Some("Asia/Shanghai".into()),
        owner: Some(Person {
            me: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    let ms = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .timestamp_millis()
    };
    *h.script.changes.lock().unwrap() = vec![Changes {
        events: vec![
            // Personal 00:00 -> next-day 00:00 event (e.g. leave / OOO sent as timestamps)
            RemoteEvent {
                id: "ooo-1".into(),
                title: Some("Annual Leave".into()),
                start: When::at(ms("2026-11-19T00:00:00+08:00")),
                end: When::at(ms("2026-11-20T00:00:00+08:00")),
                ..Default::default()
            },
            // Multi-day 00:00 -> 23:59:59 freeze window
            RemoteEvent {
                id: "freeze-1".into(),
                title: Some("Release Freeze".into()),
                start: When::at(ms("2026-11-18T00:00:00+08:00")),
                end: When::at(ms("2026-11-20T23:59:59+08:00")),
                ..Default::default()
            },
            // Normal timed meeting on 2026-11-19
            ev("m-1", "m-1", "2026-11-19T14:00:00+08:00", 60, "Design Sync"),
        ],
        cursor: Some("c1".into()),
        ..Default::default()
    }];

    let conn = h.connect("cal_script", &[]).await;
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");

    let (s, ag) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-18&to=2026-11-21",
            None,
        )
        .await;
    assert_eq!(s, 200, "{ag}");
    let ooo = find(&ag, "Annual Leave");
    let freeze = find(&ag, "Release Freeze");
    let sync = find(&ag, "Design Sync");
    assert_eq!(ooo["all_day"], true, "{ooo}");
    assert_eq!(ooo["start"], "2026-11-19", "{ooo}");
    assert_eq!(ooo["end"], "2026-11-19", "{ooo}");
    assert_eq!(freeze["all_day"], true, "{freeze}");
    assert_eq!(freeze["start"], "2026-11-18", "{freeze}");
    assert_eq!(freeze["end"], "2026-11-20", "{freeze}");
    assert_eq!(sync["all_day"], false, "{sync}");
    assert!(
        sync.get("conflicts_with").is_none(),
        "normalized all-day events must not mark timed meetings as conflicting: {sync}"
    );

    // Free/busy only sees the 14:00–15:00 timed meeting, not the normalized all-day events
    let (s, fb) = h
        .call(
            "GET",
            "/calendar/freebusy?party=me&from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(s, 200, "{fb}");
    assert_eq!(fb["busy"].as_array().unwrap().len(), 1, "{fb}");
}

#[tokio::test(flavor = "multi_thread")]
async fn calendar_agenda_follows_user_timezone_or_hub_never_hardcoded_utc() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-19T02:00:00Z"));
    let _conn = h.connect("cal_demo", &[("tz", "Asia/Shanghai")]).await;

    // 1) New/unset user (even with a notification_policies row): follows Hub machine timezone.
    h.env
        .store()
        .write(|w| steve_store::TimezoneSettings(w).set_user(ME, None))
        .unwrap();
    let hub_tz = steve_runtime::tz::Zone::system().name();
    let (st, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["range"]["tz"], hub_tz);

    // 2) Explicit "UTC" is preserved when the user chose it.
    h.env
        .store()
        .write(|w| steve_store::TimezoneSettings(w).set_user(ME, Some("UTC")))
        .unwrap();
    let (st, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["range"]["tz"], "UTC");

    // 3) Explicit non-UTC zone immediately controls calendar range display.
    h.env
        .store()
        .write(|w| steve_store::TimezoneSettings(w).set_user(ME, Some("America/Los_Angeles")))
        .unwrap();
    let (st, v) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-19&to=2026-11-19",
            None,
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["range"]["tz"], "America/Los_Angeles");
}

#[tokio::test(flavor = "multi_thread")]
async fn calendar_sync_wakes_and_clears_backoff_on_connection_recovery() {
    let h = setup().await;
    let t0 = at("2026-11-18T08:00:00+08:00");
    h.env.clock.set(t0);
    *h.script.fail.lock().unwrap() = Some(SourceError::Transient("upstream down".into()));
    let conn = h.connect("cal_script", &[]).await;
    let task = h.cal.clone().task();

    // Fail #1 at t0 -> backoff poll_ms * 2 = 10m
    eventually_sync("first failure sets 10m deadline", || {
        h.script.calendar_calls.load(Ordering::Relaxed) >= 1
            && h.cal.sync_deadline(&conn) == Some(t0 + 10 * 60_000)
    })
    .await;

    // Fail #2 at t0 + 10m -> backoff poll_ms * 4 = 20m (deadline t0 + 30m)
    h.env.clock.advance(10 * 60_000);
    eventually_sync("second failure sets 20m deadline", || {
        h.script.calendar_calls.load(Ordering::Relaxed) >= 2
            && h.cal.sync_deadline(&conn) == Some(t0 + 30 * 60_000)
    })
    .await;

    // Fail #3 at t0 + 30m -> status becomes "error" and backoff = 40m (deadline t0 + 70m, far > 60s)
    h.env.clock.advance(20 * 60_000);
    eventually_sync(
        "third failure marks connection error with 40m backoff",
        || {
            h.script.calendar_calls.load(Ordering::Relaxed) >= 3
                && h.cal.sync_deadline(&conn) == Some(t0 + 70 * 60_000)
                && h.env
                    .store()
                    .read(|r| steve_store::Connections(r).get(&conn))
                    .unwrap()
                    .is_some_and(|r| r.status == "error")
        },
    )
    .await;

    // Recover upstream and report Health::Ok without advancing the clock past 60s.
    let calls_before = h.script.calendar_calls.load(Ordering::Relaxed);
    *h.script.fail.lock().unwrap() = None;
    *h.script.calendars.lock().unwrap() = vec![RemoteCalendar {
        id: "team".into(),
        name: "Team".into(),
        role: Some("owner".into()),
        ..Default::default()
    }];
    let recovered_at = h.now();
    h.conns.cx(WS, &conn).unwrap().report(Health::Ok).await;

    eventually_sync(
        "calendar sync wakes immediately on Health::Ok recovery",
        || {
            h.script.calendar_calls.load(Ordering::Relaxed) > calls_before
                && !h.calendars(&conn).is_empty()
                && h.cal.sync_deadline(&conn) == Some(recovered_at + 5 * 60_000)
        },
    )
    .await;

    assert!(
        h.now() - recovered_at < 60_000,
        "calendar sync must run within 60s after Health::Ok recovery: elapsed_ms={}",
        h.now() - recovered_at
    );
    assert_eq!(h.calendars(&conn)[0].name, "Team");
    let (st, src) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(st, 200, "{src}");
    assert!(src["last_error"].is_null(), "{src}");
    task.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn calendar_sync_wakes_and_clears_backoff_on_reauth_and_cal_read_enable() {
    let h = setup().await;
    let t0 = at("2026-11-18T08:00:00+08:00");
    h.env.clock.set(t0);
    *h.script.fail.lock().unwrap() = Some(SourceError::Transient("temp glitch".into()));
    let conn = h.connect("cal_script", &[]).await;
    let task = h.cal.clone().task();

    // 1) Backoff fence set to t0 + 10m; turning cal.read off then back on lifts backoff immediately.
    eventually_sync("initial failure sets 10m backoff", || {
        h.script.calendar_calls.load(Ordering::Relaxed) >= 1
            && h.cal.sync_deadline(&conn) == Some(t0 + 10 * 60_000)
    })
    .await;

    h.conns.patch(&me(), &conn, None, Some(vec![])).unwrap();
    let calls_before_cap = h.script.calendar_calls.load(Ordering::Relaxed);
    *h.script.fail.lock().unwrap() = None;
    *h.script.calendars.lock().unwrap() = vec![RemoteCalendar {
        id: "work".into(),
        name: "Work".into(),
        role: Some("owner".into()),
        ..Default::default()
    }];
    h.conns
        .patch(&me(), &conn, None, Some(vec!["cal.read".into()]))
        .unwrap();

    eventually_sync("re-enabling cal.read wakes sync immediately", || {
        h.script.calendar_calls.load(Ordering::Relaxed) > calls_before_cap
            && !h.calendars(&conn).is_empty()
            && h.cal.sync_deadline(&conn) == Some(t0 + 5 * 60_000)
    })
    .await;
    assert_eq!(h.now(), t0, "cap enable must wake without advancing clock");

    // 2) Next poll at +5m fails with backoff = t0 + 15m; put_credential (reauth) lifts it immediately.
    *h.script.fail.lock().unwrap() = Some(SourceError::Transient("stale session".into()));
    h.env.clock.advance(5 * 60_000);
    let t1 = h.now();
    eventually_sync("poll failure sets 10m backoff", || {
        h.cal.sync_deadline(&conn) == Some(t1 + 10 * 60_000)
    })
    .await;

    let calls_before_reauth = h.script.calendar_calls.load(Ordering::Relaxed);
    *h.script.fail.lock().unwrap() = None;
    *h.script.calendars.lock().unwrap() = vec![
        RemoteCalendar {
            id: "work".into(),
            name: "Work".into(),
            role: Some("owner".into()),
            ..Default::default()
        },
        RemoteCalendar {
            id: "reauthed".into(),
            name: "Reauthed".into(),
            role: Some("owner".into()),
            ..Default::default()
        },
    ];
    h.conns
        .put_credential(&me(), &conn, &BTreeMap::new())
        .await
        .unwrap();

    eventually_sync("reauth wakes sync immediately", || {
        h.script.calendar_calls.load(Ordering::Relaxed) > calls_before_reauth
            && h.calendars(&conn).len() == 2
            && h.cal.sync_deadline(&conn) == Some(t1 + 5 * 60_000)
    })
    .await;
    assert_eq!(h.now(), t1, "reauth must wake without advancing clock");
    task.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn calendar_source_exposes_missing_permission_and_auth_errors() {
    let h = setup().await;
    let t0 = at("2026-11-18T08:00:00+08:00");
    h.env.clock.set(t0);
    let conn = h.connect("cal_script", &[]).await;

    *h.script.fail.lock().unwrap() = Some(SourceError::MissingPermission {
        scope: Some("calendar.read".into()),
        message: "missing calendar.read scope".into(),
    });
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert_eq!(r.errors.len(), 1);
    assert!(h.calendars(&conn).is_empty());

    let (st, list) = h.call("GET", "/calendar/sources", None).await;
    assert_eq!(st, 200, "{list}");
    let entry = list
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["connection_id"] == conn)
        .unwrap_or_else(|| panic!("missing connection in {list}"));
    assert_eq!(entry["calendars"], json!([]));
    assert_eq!(entry["last_error"]["kind"], "missing_permission");
    assert_eq!(entry["last_error"]["scope"], "calendar.read");
    assert_eq!(
        entry["last_error"]["message"],
        "missing calendar.read scope"
    );
    assert_eq!(entry["last_error"]["at_ms"], t0);

    // Succeeding sync clears last_error.
    *h.script.fail.lock().unwrap() = None;
    *h.script.calendars.lock().unwrap() = vec![RemoteCalendar {
        id: "primary".into(),
        name: "Primary".into(),
        role: Some("owner".into()),
        ..Default::default()
    }];
    let r = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(r.errors.is_empty(), "{r:?}");
    let (st, src) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(st, 200, "{src}");
    assert!(src["last_error"].is_null(), "{src}");

    // Auth error preserves SourceErrorKind::Auth while marking connection status="reauth".
    h.env.clock.advance(2 * 60_000);
    *h.script.fail.lock().unwrap() = Some(SourceError::Auth("token expired".into()));
    let (st, sync_res) = h
        .call("POST", &format!("/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(st, 200, "{sync_res}");
    assert_eq!(sync_res["report"]["errors"][0][1], "token expired");
    let err = h.cal.last_source_error(&conn).expect("auth error recorded");
    assert_eq!(err.kind, SourceErrorKind::Auth);
    assert_eq!(err.message, "token expired");
    assert_eq!(
        h.env
            .store()
            .read(|r| steve_store::Connections(r).get(&conn))
            .unwrap()
            .unwrap()
            .status,
        "reauth"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn last_errors_prunes_deleted_and_revoked_while_keeping_reauth_and_paused() {
    let h = setup().await;
    let t0 = at("2026-11-18T08:00:00+08:00");
    h.env.clock.set(t0);

    let c_del = h.connect("cal_script", &[]).await;
    let c_revoked = h.connect("cal_script", &[]).await;
    let c_reauth = h.connect("cal_script", &[]).await;
    let c_paused = h.connect("cal_script", &[]).await;

    *h.script.fail.lock().unwrap() = Some(SourceError::Transient("down".into()));
    for c in [&c_del, &c_revoked, &c_reauth, &c_paused] {
        h.cal.sync_connection(WS, c, false).await.unwrap();
    }
    assert_eq!(h.cal.last_error_count(), 4);

    // 1) Delete c_del
    h.conns.disconnect(&me(), &c_del).await.unwrap();
    // 2) Mark c_revoked as revoked directly in store (as upstream revocation does)
    h.env
        .store()
        .write(|tx| {
            let mut row = steve_store::Connections(tx)
                .get(&c_revoked)?
                .expect("revoked row");
            row.status = "revoked".into();
            steve_store::Connections(tx).update(&row, t0)
        })
        .unwrap();
    // 3) Transition c_reauth via Auth error
    *h.script.fail.lock().unwrap() = Some(SourceError::Auth("token revoked".into()));
    h.cal.sync_connection(WS, &c_reauth, false).await.unwrap();
    // 4) Pause c_paused
    h.conns.patch(&me(), &c_paused, Some(true), None).unwrap();

    // Proactive pruning during tick drops deleted & revoked without touching reauth or paused.
    h.cal.tick().await;

    assert_eq!(h.cal.last_error_count(), 2);
    assert!(h.cal.last_source_error(&c_reauth).is_some());
    assert!(h.cal.last_source_error(&c_paused).is_some());
    assert!(h.cal.last_source_error(&c_del).is_none());
    assert!(h.cal.last_source_error(&c_revoked).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn event_sync_restores_failed_calendar_when_connection_recovers_mid_loop() {
    let h = setup().await;
    let t0 = at("2026-11-18T08:00:00+08:00");
    h.env.clock.set(t0);

    *h.script.calendars.lock().unwrap() = vec![
        RemoteCalendar {
            id: "c1".into(),
            name: "First".into(),
            role: Some("owner".into()),
            ..Default::default()
        },
        RemoteCalendar {
            id: "c2".into(),
            name: "Second".into(),
            role: Some("owner".into()),
            ..Default::default()
        },
    ];
    let conn = h.connect("cal_script", &[]).await;
    let rep = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(rep.errors.is_empty(), "{rep:?}");

    // Drive connection into status="error".
    let conns_cx = h.conns.cx(WS, &conn).unwrap();
    for _ in 0..3 {
        conns_cx.report(Health::Failed("temporary".into())).await;
    }
    assert_eq!(
        h.env
            .store()
            .read(|r| steve_store::Connections(r).get(&conn))
            .unwrap()
            .unwrap()
            .status,
        "error"
    );

    // Calendar 1 fails with Transient; during Calendar 2's changes() call the connection recovers
    // with Health::Ok and Calendar 2 returns Transient too.
    let conns_cb = h.conns.clone();
    let conn_cb = conn.clone();
    let rt = tokio::runtime::Handle::current();
    *h.script.on_changes.lock().unwrap() = Some(Box::new(move |cal_id, _| {
        if cal_id == "c1" {
            Some(Err(SourceError::Transient("cal1 stale err".into())))
        } else {
            let conns = conns_cb.clone();
            let cid = conn_cb.clone();
            let rt = rt.clone();
            std::thread::spawn(move || {
                rt.block_on(async move {
                    conns.cx(WS, &cid).unwrap().report(Health::Ok).await;
                });
            })
            .join()
            .unwrap();
            Some(Err(SourceError::Transient("cal2 stale err".into())))
        }
    }));

    let rep = h.cal.sync_connection(WS, &conn, false).await.unwrap();
    assert!(
        rep.skipped,
        "concurrent recovery must abort stale error: {rep:?}"
    );
    assert!(
        rep.errors.is_empty(),
        "stale per-calendar errors must be cleared: {rep:?}"
    );
    assert!(h.cal.last_source_error(&conn).is_none());
    for cal in h.calendars(&conn) {
        assert_eq!(
            cal.sync_state, "ok",
            "calendar {} must not retain stale error state after mid-loop recovery",
            cal.name
        );
        assert!(cal.sync_error.is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_source_keeps_19_calendars_and_events_read_only_and_resumes_immediately() {
    let h = setup().await;
    let t0 = at("2026-11-18T10:00:00+08:00");
    h.env.clock.set(t0);

    // Production-shaped fixture: 19 calendars (2 owner, 15 reader, 2 free/busy) and 24 current-week events.
    let mut remote_cals = Vec::with_capacity(19);
    for i in 0..19 {
        let (role, name) = match i {
            0 => ("owner", "Work".to_string()),
            1 => ("owner", "Personal".to_string()),
            2..=16 => ("reader", format!("Team Calendar {}", i - 1)),
            _ => ("free_busy", format!("Colleague Busy {}", i - 16)),
        };
        remote_cals.push(RemoteCalendar {
            id: format!("rcal_{i}"),
            name,
            role: Some(role.into()),
            ..Default::default()
        });
    }
    *h.script.calendars.lock().unwrap() = remote_cals;

    let mut week_events = Vec::with_capacity(24);
    for i in 0..24 {
        let day_offset = i64::from(i % 5);
        let hour = 9 + i64::from(i / 5) * 2;
        let start_ms = at("2026-11-16T00:00:00+08:00") + day_offset * DAY + hour * 3_600_000;
        week_events.push(RemoteEvent {
            id: format!("rev_{i}"),
            title: Some(format!("Weekly Event {i}")),
            start: When::at(start_ms),
            end: When::at(start_ms + 3_600_000),
            ..Default::default()
        });
    }
    *h.script.all.lock().unwrap() = week_events;

    let conn = h.connect("cal_script", &[]).await;
    let disabled_cal_conn = h.connect("cal_script", &[]).await;
    h.conns
        .patch(&me(), &disabled_cal_conn, None, Some(vec![]))
        .unwrap();
    let ics_conn = h.connect("ics", &[]).await;

    let task = h.cal.clone().task();
    eventually_sync("initial 19-calendar sync finishes", || {
        h.calendars(&conn).len() == 19
            && h.cal.sync_deadline(&conn) == Some(t0 + 5 * 60_000)
            && !h
                .calendars(&conn)
                .iter()
                .any(|c| h.events(&c.id).is_empty())
    })
    .await;

    let cals = h.calendars(&conn);
    assert_eq!(cals.len(), 19);
    let sample_cal_id = cals
        .iter()
        .find(|c| c.name == "Work")
        .expect("Work calendar")
        .id
        .clone();
    let sample_ev_id = h.events(&sample_cal_id)[0].id.clone();
    let first_cal_calls = h.script.calendar_calls.load(Ordering::Relaxed);
    let first_chg_calls = h.script.changes_calls.load(Ordering::Relaxed);
    let first_list_calls = h.script.list_calls.load(Ordering::Relaxed);
    let first_get_calls = h.script.get_calls.load(Ordering::Relaxed);

    // Pause both connections (plus keep cal.read off on disabled_cal_conn); advance clock 30m and tick.
    h.conns.patch(&me(), &conn, Some(true), None).unwrap();
    h.conns
        .patch(&me(), &disabled_cal_conn, Some(true), None)
        .unwrap();
    h.conns.patch(&me(), &ics_conn, Some(true), None).unwrap();
    h.env.clock.advance(30 * 60_000);
    h.cal.tick().await;
    let t_paused = h.now();

    assert_eq!(
        (
            h.script.calendar_calls.load(Ordering::Relaxed),
            h.script.changes_calls.load(Ordering::Relaxed),
            h.script.list_calls.load(Ordering::Relaxed),
            h.script.get_calls.load(Ordering::Relaxed),
        ),
        (
            first_cal_calls,
            first_chg_calls,
            first_list_calls,
            first_get_calls
        ),
        "paused connections must trigger zero external calls"
    );

    // GET /calendar/sources still lists paused connections (19 calendars + last_synced_at),
    // while explicitly cal.read-disabled connections stay excluded.
    let (st, list) = h.call("GET", "/calendar/sources", None).await;
    assert_eq!(st, 200, "{list}");
    let arr = list.as_array().unwrap();
    assert!(
        !arr.iter().any(|x| x["connection_id"] == disabled_cal_conn),
        "paused connection with cal.read disabled must stay hidden: {list}"
    );
    let paused_src = arr
        .iter()
        .find(|x| x["connection_id"] == conn)
        .unwrap_or_else(|| panic!("paused source missing from {list}"));
    assert_eq!(paused_src["status"], "paused");
    assert_eq!(paused_src["read_only"], true);
    assert_eq!(paused_src["last_synced_at"], t0);
    assert_eq!(paused_src["calendars"].as_array().unwrap().len(), 19);

    let (st, single) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(st, 200, "{single}");
    assert_eq!(single["status"], "paused");
    assert_eq!(single["read_only"], true);
    assert_eq!(single["last_synced_at"], t0);
    assert_eq!(single["calendars"].as_array().unwrap().len(), 19);

    let (st, all_cals) = h.call("GET", "/calendar/calendars", None).await;
    assert_eq!(st, 200, "{all_cals}");
    assert_eq!(all_cals.as_array().unwrap().len(), 19);

    let (st, agenda) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-16&to=2026-11-22",
            None,
        )
        .await;
    assert_eq!(st, 200, "{agenda}");
    let agenda_titles = titles(&agenda);
    for i in 0..24 {
        let want = format!("Weekly Event {i}");
        assert!(
            agenda_titles.contains(&want),
            "missing cached event {want} while paused"
        );
    }

    // tools::GET answers from cache with zero live RPC calls.
    let cx = McpCx {
        ws: WS.into(),
        user: ME.into(),
        bot_id: "agent".into(),
        item_id: None,
        session_id: Some("s_paused".into()),
        ..Default::default()
    };
    let tool_ev: Value = serde_json::from_str(
        &tools::call(&h.cal, &cx, tools::GET, &json!({"event": sample_ev_id}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tool_ev["live"], false);

    // Paused connection enforces strict read-only (POST /sync, PATCH calendar, PUT /ics rejected 409).
    let (st, sync_err) = h
        .call("POST", &format!("/calendar/sources/{conn}/sync"), None)
        .await;
    assert_eq!(st, 409, "{sync_err}");
    assert_eq!(sync_err["reason"], "calendar.paused");

    for payload in [
        json!({"color": "#8b5cf6"}),
        json!({"enabled": false}),
        json!({"detail": "busy"}),
    ] {
        let (st, edit_err) = h
            .call(
                "PATCH",
                &format!("/calendar/calendars/{sample_cal_id}"),
                Some(payload),
            )
            .await;
        assert_eq!(st, 409, "{edit_err}");
        assert_eq!(edit_err["reason"], "calendar.paused");
    }
    let work_after = h
        .calendars(&conn)
        .into_iter()
        .find(|c| c.id == sample_cal_id)
        .expect("Work calendar after rejected PATCHes");
    assert!(work_after.enabled);
    assert_eq!(work_after.detail, "full");
    assert!(!work_after.color_set);

    let (st, ics_src) = h
        .call("GET", &format!("/calendar/sources/{ics_conn}"), None)
        .await;
    assert_eq!(st, 200, "{ics_src}");
    assert_eq!(ics_src["status"], "paused");
    assert_eq!(ics_src["read_only"], true);
    assert!(ics_src["last_synced_at"].is_null());

    let (st, upload_err) = h
        .call(
            "PUT",
            &format!("/calendar/sources/{ics_conn}/ics"),
            Some(json!({"name": "a.ics", "text": "BEGIN:VCALENDAR\nEND:VCALENDAR\n"})),
        )
        .await;
    assert_eq!(st, 409, "{upload_err}");
    assert_eq!(upload_err["reason"], "calendar.paused");

    // Verify still zero external calls across all paused API & tool interactions.
    assert_eq!(
        (
            h.script.calendar_calls.load(Ordering::Relaxed),
            h.script.changes_calls.load(Ordering::Relaxed),
            h.script.list_calls.load(Ordering::Relaxed),
            h.script.get_calls.load(Ordering::Relaxed),
        ),
        (
            first_cal_calls,
            first_chg_calls,
            first_list_calls,
            first_get_calls
        ),
        "paused read/write attempts must never touch external provider"
    );

    // Resume wakes calendar sync immediately (without advancing FakeClock) and pulls new events.
    let resume_start = at("2026-11-18T15:00:00+08:00");
    *h.script.on_changes.lock().unwrap() = Some(Box::new(move |cal_id, _| {
        (cal_id == "rcal_0").then(|| {
            Ok(Changes {
                events: vec![RemoteEvent {
                    id: "rev_post_resume".into(),
                    title: Some("Post-resume sync".into()),
                    start: When::at(resume_start),
                    end: When::at(resume_start + 3_600_000),
                    ..Default::default()
                }],
                cursor: Some("resumed".into()),
                ..Default::default()
            })
        })
    }));
    h.conns.patch(&me(), &conn, Some(false), None).unwrap();

    eventually_sync("resumed connection wakes and syncs immediately", || {
        h.script.calendar_calls.load(Ordering::Relaxed) > first_cal_calls
            && h.events(&sample_cal_id)
                .iter()
                .any(|e| e.title.as_deref() == Some("Post-resume sync"))
            && h.cal.sync_deadline(&conn) == Some(t_paused + 5 * 60_000)
    })
    .await;

    assert_eq!(
        h.now(),
        t_paused,
        "resuming a paused connection must wake sync without advancing the clock"
    );
    let (st, resumed_src) = h
        .call("GET", &format!("/calendar/sources/{conn}"), None)
        .await;
    assert_eq!(st, 200, "{resumed_src}");
    assert_eq!(resumed_src["status"], "ok");
    assert_eq!(resumed_src["read_only"], false);
    assert_eq!(resumed_src["last_synced_at"], t_paused);

    let (st, resumed_agenda) = h
        .call(
            "GET",
            "/calendar/events?from=2026-11-16&to=2026-11-22",
            None,
        )
        .await;
    assert_eq!(st, 200, "{resumed_agenda}");
    assert!(titles(&resumed_agenda).contains(&"Post-resume sync".to_string()));
    task.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn call_scoped_isolates_connections_and_rejects_other_people() {
    let h = setup().await;
    h.env.clock.set(at("2026-11-18T08:00:00+08:00"));
    let chen = h.contact("陈默", steve_calendar::sources::DEMO_COLLEAGUE);

    // Connect both cal_demo (conn_a) and cal_script (conn_b).
    let conn_a = h.connect("cal_demo", &[("tz", "Asia/Shanghai")]).await;
    assert!(
        h.cal
            .sync_connection(WS, &conn_a, false)
            .await
            .unwrap()
            .source
    );

    *h.script.calendars.lock().unwrap() = vec![RemoteCalendar {
        id: "b_priv".into(),
        name: "B Private".into(),
        role: Some("owner".into()),
        ..Default::default()
    }];
    let t0 = at("2026-11-19T11:00:00+08:00");
    *h.script.all.lock().unwrap() = vec![RemoteEvent {
        id: "rev_b".into(),
        title: Some("B Connection Event".into()),
        start: When::at(t0),
        end: When::at(t0 + 3_600_000),
        ..Default::default()
    }];
    let conn_b = h.connect("cal_script", &[]).await;
    assert!(
        h.cal
            .sync_connection(WS, &conn_b, false)
            .await
            .unwrap()
            .source
    );

    let a_cals = h.calendars(&conn_a);
    let a_mine_cal = a_cals
        .iter()
        .find(|c| c.role == "owner")
        .expect("demo owner calendar");
    let a_person_cal = a_cals
        .iter()
        .find(|c| c.party_id.as_deref() == Some(chen.as_str()))
        .expect("demo colleague person calendar");
    let a_mine_ev = h
        .events(&a_mine_cal.id)
        .into_iter()
        .next()
        .expect("demo owner event");
    let a_person_ev = h
        .events(&a_person_cal.id)
        .into_iter()
        .next()
        .expect("demo person event");
    let b_cal = &h.calendars(&conn_b)[0];
    let b_ev = &h.events(&b_cal.id)[0];

    let cx = McpCx {
        ws: WS.into(),
        user: ME.into(),
        bot_id: "steve".into(),
        item_id: None,
        session_id: None,
        ..Default::default()
    };
    let scope_a = tools::CalendarReadScope {
        allowed_connections: Some(std::collections::HashSet::from([conn_a.clone()])),
        allow_other_people: false,
    };

    // Agenda sees conn_a owner events, omits conn_b and Person events.
    let agenda: Value = serde_json::from_str(
        &tools::call_scoped(
            &h.cal,
            &cx,
            &scope_a,
            tools::AGENDA,
            &json!({"from": "2026-11-18", "to": "2026-11-22"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let agenda_titles = titles(&agenda);
    assert!(
        agenda_titles.contains(&a_mine_ev.title.clone().unwrap()),
        "{agenda}"
    );
    assert!(
        !agenda_titles.contains(&"B Connection Event".to_string()),
        "{agenda}"
    );
    assert!(
        !agenda_titles.contains(&a_person_ev.title.clone().unwrap_or_default()),
        "{agenda}"
    );

    // Search omits conn_b events under scope_a.
    let search_b: Value = serde_json::from_str(
        &tools::call_scoped(
            &h.cal,
            &cx,
            &scope_a,
            tools::SEARCH,
            &json!({"query": "B Connection Event"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(titles(&search_b).is_empty(), "{search_b}");

    // GET succeeds for conn_a owner event, refuses conn_b and Person events.
    let got_a: Value = serde_json::from_str(
        &tools::call_scoped(
            &h.cal,
            &cx,
            &scope_a,
            tools::GET,
            &json!({"event": a_mine_ev.id}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(got_a["id"], a_mine_ev.id);
    assert!(
        tools::call_scoped(
            &h.cal,
            &cx,
            &scope_a,
            tools::GET,
            &json!({"event": b_ev.id}),
        )
        .await
        .is_err()
    );
    assert!(
        tools::call_scoped(
            &h.cal,
            &cx,
            &scope_a,
            tools::GET,
            &json!({"event": a_person_ev.id}),
        )
        .await
        .is_err()
    );

    // FIND_TIME works for self (`[]` or `["me"]`) and rejects other people without enumerating contacts.
    for people in [json!([]), json!(["me"])] {
        let slots: Value = serde_json::from_str(
            &tools::call_scoped(
                &h.cal,
                &cx,
                &scope_a,
                tools::FIND_TIME,
                &json!({"people": people, "duration_min": 30, "from": "2026-11-19T09:00", "to": "2026-11-19"}),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(!slots["slots"].as_array().unwrap().is_empty(), "{slots}");
    }
    let err_known = tools::call_scoped(
        &h.cal,
        &cx,
        &scope_a,
        tools::FIND_TIME,
        &json!({"people": ["陈默"], "duration_min": 30}),
    )
    .await
    .unwrap_err();
    let err_id = tools::call_scoped(
        &h.cal,
        &cx,
        &scope_a,
        tools::FIND_TIME,
        &json!({"people": [chen], "duration_min": 30}),
    )
    .await
    .unwrap_err();
    let err_unknown = tools::call_scoped(
        &h.cal,
        &cx,
        &scope_a,
        tools::FIND_TIME,
        &json!({"people": ["不存在的同事"], "duration_min": 30}),
    )
    .await
    .unwrap_err();
    assert_eq!(err_known, err_unknown);
    assert_eq!(err_id, err_unknown);

    // Default unrestricted `tools::call` still sees both connections and colleague free/busy.
    let unfiltered: Value = serde_json::from_str(
        &tools::call(
            &h.cal,
            &cx,
            tools::AGENDA,
            &json!({"from": "2026-11-18", "to": "2026-11-22"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(titles(&unfiltered).contains(&"B Connection Event".to_string()));
    assert!(
        tools::call(
            &h.cal,
            &cx,
            tools::FIND_TIME,
            &json!({"people": ["陈默"], "duration_min": 30, "from": "2026-11-19T09:00", "to": "2026-11-19"}),
        )
        .await
        .is_ok()
    );
}
