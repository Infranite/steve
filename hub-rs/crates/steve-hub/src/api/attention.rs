//! Authenticated PERSONAL attention projection. No private SSE or duplicate business storage.
//! `cursor` is snapshot pagination, NOT an incremental event cursor. Complete every page before
//! establishing/replacing a baseline; changed source membership returns 409 and requires restart.
//! `if_snapshot` (single category) returns `unchanged=true` without retransmitting its entries.
use std::time::Instant;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use steve_modules::{ApiError, ApiResult, Body, Caller, Modules};
use steve_store::{StoreError, attention};
use steve_types::{AWAY_SUMMARY_MIN_GAP_MS, AttentionSeenResponse, AttentionSinceResponse};

pub fn routes() -> Router<Modules> {
    Router::new()
        .route("/me/attention", get(list))
        .route("/me/attention/read", post(read))
        .route("/me/attention/seen", put(mark_seen))
        .route("/me/attention/since", get(since))
        .route("/me/attention/replies/{id}", get(reply))
}
fn error(e: StoreError) -> ApiError {
    match e {
        StoreError::Conflict(s) => ApiError::conflict(s),
        StoreError::NotFound(s) => ApiError::not_found(s),
        e => e.into(),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    kind: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
    if_snapshot: Option<String>,
}
async fn list(
    State(m): State<Modules>,
    who: Caller,
    Query(q): Query<List>,
) -> ApiResult<Json<Value>> {
    let limit = q.limit.unwrap_or(50);
    if !(1..=100).contains(&limit)
        || q.kind
            .as_deref()
            .is_some_and(|k| !attention::KINDS.contains(&k))
        || (q.kind.is_none() && (q.cursor.is_some() || q.if_snapshot.is_some()))
        || (q.cursor.is_some() && q.if_snapshot.is_some())
    {
        return Err(ApiError::invalid(
            "attention kind, limit or cursor combination",
        ));
    }
    m.blocking(move |m| {
        m.store.read(|r| -> ApiResult<_> {
            steve_store::feed::member(r, &who.ws, &who.me).map_err(error)?;
            let viewer = steve_store::base::Viewer::bare(&who.ws, &who.me);
            let now = m.clock.now();
            let mut categories = vec![];
            for kind in attention::KINDS {
                if q.kind.as_deref().is_some_and(|k| k != kind) {
                    continue;
                }
                if kind == "feed" {
                    categories.push(
                        attention::feed_page(
                            r,
                            &who.ws,
                            &who.me,
                            q.cursor.as_deref(),
                            q.if_snapshot.as_deref(),
                            limit,
                            now,
                        )
                        .map_err(error)?,
                    );
                    continue;
                }
                let (entries, upper) = match kind {
                    "replies" => attention::replies(r, &who.ws, &who.me).map_err(error)?,
                    "pending" => (
                        attention::pending(r, &who.ws, &who.me, now).map_err(error)?,
                        0,
                    ),
                    _ => (
                        steve_channels::conversations::attention(r, &who.ws, &viewer, now)?,
                        0,
                    ),
                };
                categories.push(
                    attention::page(
                        r,
                        &who.ws,
                        &who.me,
                        kind,
                        entries,
                        upper,
                        q.cursor.as_deref(),
                        q.if_snapshot.as_deref(),
                        limit,
                        now,
                    )
                    .map_err(error)?,
                );
            }
            Ok(Json(json!({
                "v": 1,
                "epoch": attention::epoch(r).map_err(error)?,
                "user_id": who.me,
                "workspace_id": who.ws,
                "history_policy": "since_attention_v1",
                "categories": categories
            })))
        })
    })
    .await
}
async fn reply(
    State(m): State<Modules>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    m.blocking(move |m| {
        let (id, created) = m
            .store
            .read(|c| attention::reply(c, &who.ws, &who.me, &id))
            .map_err(error)?;
        Ok(Json(json!({"id":id,"created":created})))
    })
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    snapshot: String,
    through_id: String,
}
async fn read(
    State(m): State<Modules>,
    who: Caller,
    Body(b): Body<Read>,
) -> ApiResult<Json<Value>> {
    m.blocking(move |m| {
        let updated = m
            .store
            .write(|tx| {
                attention::read_replies(
                    tx,
                    &who.ws,
                    &who.me,
                    &b.snapshot,
                    &b.through_id,
                    m.clock.now(),
                )
            })
            .map_err(error)?;
        Ok(Json(json!({"updated":updated})))
    })
    .await
}

/// `PUT /api/me/attention/seen`: record the current time as this member's last-seen moment so
/// away summaries agree across devices without resetting other notification state.
async fn mark_seen(
    State(m): State<Modules>,
    who: Caller,
) -> ApiResult<Json<AttentionSeenResponse>> {
    m.blocking(move |m| {
        let now = m.clock.now().max(0);
        let seen_at = m.store.write(|tx| -> ApiResult<i64> {
            steve_store::feed::member(tx, &who.ws, &who.me).map_err(error)?;
            Ok(tx
                .member_settings()
                .mark_attention_seen(&who.ws, &who.me, now, now)?)
        })?;
        Ok(Json(AttentionSeenResponse { seen_at }))
    })
    .await
}

/// `GET /api/me/attention/since`: typed away summary counts since this member's stored last-seen moment.
async fn since(State(m): State<Modules>, who: Caller) -> ApiResult<Json<AttentionSinceResponse>> {
    let started = Instant::now();
    let res = m
        .blocking(move |m| {
            let now = m.clock.now().max(0);
            m.store.read(|r| -> ApiResult<AttentionSinceResponse> {
                steve_store::feed::member(r, &who.ws, &who.me).map_err(error)?;
                let seen_at = r.member_settings().attention_seen_at(&who.ws, &who.me)?;
                let Some(seen) = seen_at else {
                    return Ok(AttentionSinceResponse {
                        seen_at: None,
                        now,
                        away_ms: 0,
                        show: false,
                        done_count: 0,
                        new_todos_count: 0,
                        inferred_todos_count: 0,
                        new_decisions_count: 0,
                    });
                };
                let away_ms = now.saturating_sub(seen).max(0);
                let counts = if away_ms >= AWAY_SUMMARY_MIN_GAP_MS {
                    attention::since_counts(r, &who.ws, &who.me, seen, now)?
                } else {
                    attention::AttentionSinceCounts::default()
                };
                let has_changes =
                    counts.done_count + counts.new_todos_count + counts.new_decisions_count > 0;
                Ok(AttentionSinceResponse {
                    seen_at: Some(seen),
                    now,
                    away_ms,
                    show: away_ms >= AWAY_SUMMARY_MIN_GAP_MS && has_changes,
                    done_count: counts.done_count,
                    new_todos_count: counts.new_todos_count,
                    inferred_todos_count: counts.inferred_todos_count,
                    new_decisions_count: counts.new_decisions_count,
                })
            })
        })
        .await;
    metrics::histogram!("steve_attention_since_seconds").record(started.elapsed().as_secs_f64());
    res.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_modules::testkit::{ME, TestEnv, WS, WS2, call, caller};

    fn final_reply(
        e: &TestEnv,
        ws: &str,
        user: &str,
        suffix: &str,
        status: &str,
        space: &str,
    ) -> String {
        steve_store::testkit::hub::api::seed_attention_reply(
            e.store(),
            ws,
            user,
            suffix,
            status,
            space,
        )
        .unwrap()
    }
    fn category<'a>(v: &'a Value, k: &str) -> &'a Value {
        v["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["kind"] == k)
            .unwrap()
    }
    #[tokio::test]
    async fn terminal_failure_budget_and_stopped_receipts_are_final_but_drafts_are_not() {
        let e = TestEnv::new(|_| {});
        let router = routes().with_state(e.modules.clone());
        let me = caller(WS, ME);
        for status in [
            "done",
            "stopped",
            "budget",
            "violated",
            "failed",
            "queued",
            "running",
            "interrupted",
        ] {
            final_reply(&e, WS, ME, status, status, "steve");
        }
        final_reply(&e, WS, ME, "unbound", "running", "steve");
        steve_store::testkit::hub::mutations::update_messages_id_reply_unbound_status_failed(
            e.store(),
        )
        .unwrap();
        let (s, v) = call(
            &router,
            Some(&me),
            "GET",
            "/me/attention?kind=replies",
            None,
        )
        .await;
        assert_eq!(s, 200);
        let cat = category(&v, "replies");
        assert_eq!(cat["count"], 5);
        let mut ids = cat["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(
            ids,
            [
                "reply_budget",
                "reply_done",
                "reply_failed",
                "reply_stopped",
                "reply_violated"
            ]
        );
        for id in ids {
            assert_eq!(
                call(
                    &router,
                    Some(&me),
                    "GET",
                    &format!("/me/attention/replies/{id}"),
                    None
                )
                .await
                .0,
                200
            );
        }
        assert_eq!(
            call(
                &router,
                Some(&me),
                "GET",
                "/me/attention/replies/reply_unbound",
                None
            )
            .await
            .0,
            404
        );
    }

    #[tokio::test]
    async fn personal_attention_contract_paging_reads_privacy_and_no_sse() {
        let e = TestEnv::new(|_| {});
        let router = routes().with_state(e.modules.clone());
        let me = caller(WS, ME);
        let other = caller(WS, "usr_other");
        let (s, baseline) = call(
            &router,
            Some(&me),
            "GET",
            "/me/attention?kind=replies",
            None,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(category(&baseline, "replies")["count"], 0);
        let baseline_snapshot = category(&baseline, "replies")["snapshot"].as_str().unwrap();
        final_reply(&e, WS, ME, "a", "done", "steve");
        let b = final_reply(&e, WS, ME, "b", "done", "steve");
        assert_eq!(
            call(
                &router,
                Some(&me),
                "POST",
                "/me/attention/read",
                Some(&json!({"snapshot":baseline_snapshot,"through_id":b}))
            )
            .await
            .0,
            409
        );
        final_reply(&e, WS, "usr_other", "other", "done", "steve");
        final_reply(&e, WS2, ME, "workspace", "done", "steve");
        final_reply(&e, WS, ME, "draft", "running", "steve");
        final_reply(&e, WS, ME, "channel", "done", "chan:private");
        e.take_events();
        let (s, v) = call(&router, Some(&me), "GET", "/me/attention?limit=1", None).await;
        assert_eq!(s, 200, "{v}");
        assert_eq!(v["v"], 1);
        assert!(v["epoch"].is_string());
        assert_eq!(v["categories"].as_array().unwrap().len(), 4);
        let r = category(&v, "replies");
        assert_eq!(r["count"], 2);
        assert_eq!(r["unit"], "messages");
        assert_eq!(r["entries"][0]["id"], b);
        assert_eq!(r["entries"][0]["created"], 20);
        assert!(
            r.get("snapshot").is_none(),
            "incomplete traversal issues no snapshot"
        );
        for bad_snapshot in [category(&v, "feed")["snapshot"].as_str().unwrap(), "forged"] {
            assert_eq!(
                call(
                    &router,
                    Some(&me),
                    "POST",
                    "/me/attention/read",
                    Some(&json!({"snapshot":bad_snapshot,"through_id":b}))
                )
                .await
                .0,
                409
            );
        }
        assert_eq!(
            call(
                &router,
                Some(&caller(WS, "stranger")),
                "GET",
                "/me/attention",
                None
            )
            .await
            .0,
            404
        );
        let cursor = r["next_cursor"].as_str().unwrap();
        for (method, path, body) in [
            (
                "GET",
                format!("/me/attention?kind=replies&if_snapshot={cursor}"),
                None,
            ),
            (
                "POST",
                "/me/attention/read".into(),
                Some(json!({"snapshot":cursor,"through_id":b})),
            ),
        ] {
            assert_eq!(
                call(&router, Some(&me), method, &path, body.as_ref())
                    .await
                    .0,
                409
            );
        }
        let (s, p) = call(
            &router,
            Some(&me),
            "GET",
            &format!("/me/attention?kind=replies&limit=1&cursor={cursor}"),
            None,
        )
        .await;
        assert_eq!(s, 200, "{p}");
        assert_eq!(category(&p, "replies")["entries"][0]["id"], "reply_a");
        let snapshot = category(&p, "replies")["snapshot"].as_str().unwrap();
        assert!(category(&p, "replies")["next_cursor"].is_null());
        let (s, u) = call(
            &router,
            Some(&me),
            "GET",
            &format!("/me/attention?kind=replies&if_snapshot={snapshot}"),
            None,
        )
        .await;
        assert_eq!(s, 200);
        assert_eq!(category(&u, "replies")["unchanged"], true);
        assert_eq!(category(&u, "replies")["entries"], json!([]));
        for body in [
            json!({"snapshot":snapshot,"through_id":"reply_other"}),
            json!({"snapshot":snapshot,"through_id":"reply_workspace"}),
            json!({"snapshot":snapshot,"through_id":"reply_draft"}),
        ] {
            assert_eq!(
                call(
                    &router,
                    Some(&me),
                    "POST",
                    "/me/attention/read",
                    Some(&body)
                )
                .await
                .0,
                409
            );
        }
        assert_eq!(
            call(
                &router,
                Some(&other),
                "POST",
                "/me/attention/read",
                Some(&json!({"snapshot":snapshot,"through_id":b}))
            )
            .await
            .0,
            409
        );
        assert_eq!(
            call(
                &router,
                Some(&caller(WS2, ME)),
                "GET",
                &format!("/me/attention?kind=replies&cursor={cursor}"),
                None
            )
            .await
            .0,
            409
        );
        let c = final_reply(&e, WS, ME, "later", "done", "steve");
        assert_eq!(
            call(
                &router,
                Some(&me),
                "POST",
                "/me/attention/read",
                Some(&json!({"snapshot":snapshot,"through_id":c}))
            )
            .await
            .0,
            409
        );
        assert_eq!(
            call(
                &router,
                Some(&me),
                "POST",
                "/me/attention/read",
                Some(&json!({"snapshot":snapshot,"through_id":"reply_a"}))
            )
            .await
            .0,
            200
        );
        let (_, partial) = call(
            &router,
            Some(&me),
            "GET",
            "/me/attention?kind=replies",
            None,
        )
        .await;
        assert_eq!(
            category(&partial, "replies")["count"],
            2,
            "viewing the older reply cannot acknowledge a newer off-screen reply"
        );
        for (id, updated) in [(b.as_str(), true), ("reply_a", false), (b.as_str(), false)] {
            let (s, body) = call(
                &router,
                Some(&me),
                "POST",
                "/me/attention/read",
                Some(&json!({"snapshot":snapshot,"through_id":id})),
            )
            .await;
            assert_eq!(s, 200);
            assert_eq!(body["updated"], updated);
        }
        let (_, v) = call(
            &router,
            Some(&me),
            "GET",
            "/me/attention?kind=replies",
            None,
        )
        .await;
        assert_eq!(category(&v, "replies")["count"], 1);
        assert_eq!(category(&v, "replies")["entries"][0]["id"], c);
        let path = format!("/me/attention/replies/{b}");
        let (status, lookup) = call(&router, Some(&me), "GET", &path, None).await;
        assert_eq!(status, 200);
        assert_eq!(lookup, json!({"id":b,"created":20}));
        for viewer in [&other, &caller(WS2, ME)] {
            assert_eq!(call(&router, Some(viewer), "GET", &path, None).await.0, 404);
        }
        for id in ["unknown", "reply_draft", "reply_failed", "reply_channel"] {
            assert_eq!(
                call(
                    &router,
                    Some(&me),
                    "GET",
                    &format!("/me/attention/replies/{id}"),
                    None
                )
                .await
                .0,
                404
            );
        }
        assert_eq!(
            call(
                &router,
                Some(&me),
                "GET",
                &format!("/me/attention?kind=replies&cursor={cursor}"),
                None
            )
            .await
            .0,
            409
        );
        assert!(
            e.take_events().is_empty(),
            "personal reads must not broadcast"
        );
        for path in [
            "/me/attention?limit=0",
            "/me/attention?limit=101",
            "/me/attention?kind=bad",
            "/me/attention?cursor=fake",
            "/me/attention?user_id=other",
        ] {
            assert_eq!(
                call(&router, Some(&me), "GET", path, None).await.0,
                400,
                "{path}"
            );
        }
        assert_eq!(
            call(
                &router,
                Some(&me),
                "POST",
                "/me/attention/read",
                Some(&json!({"snapshot":snapshot}))
            )
            .await
            .0,
            400
        );
        assert_eq!(
            call(&router, None, "GET", "/me/attention", None).await.0,
            401
        );
    }

    #[tokio::test]
    async fn attention_seen_and_since_enforce_30_min_threshold_and_cross_device_parity() {
        use steve_store::digest::{TodoFields, TodoInput, Todos};

        let e = TestEnv::new(|_| {});
        let router = routes().with_state(e.modules.clone());
        let me = caller(WS, ME);
        let t0 = 1_760_000_000_000_i64;
        e.clock.set(t0);

        // First visit has no prior last-seen -> show=false.
        let (st, first) = call(&router, Some(&me), "GET", "/me/attention/since", None).await;
        assert_eq!(st, 200);
        assert_eq!(first["seen_at"], json!(null));
        assert_eq!(first["show"], false);

        // Record initial seen on device A.
        let (st, marked) = call(&router, Some(&me), "PUT", "/me/attention/seen", None).await;
        assert_eq!(st, 200);
        assert_eq!(marked["seen_at"], t0);

        // Create activity after t0.
        e.store()
            .write(|w| {
                let td_done = Todos(w).insert(TodoInput {
                    ws: WS,
                    owner: ME,
                    fields: &TodoFields {
                        text: "Done item".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    source: "you",
                    writer: ME,
                    packet: None,
                    inferred_kind: None,
                    now: t0 + 1_000,
                })?;
                Todos(w).set_state(WS, &td_done, "done", None, t0 + 2_000)?;
                Todos(w).insert(TodoInput {
                    ws: WS,
                    owner: ME,
                    fields: &TodoFields {
                        text: "From steve".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    source: "steve",
                    writer: "bot_digest",
                    packet: None,
                    inferred_kind: None,
                    now: t0 + 3_000,
                })?;
                Ok::<(), steve_store::StoreError>(())
            })
            .unwrap();

        // After 10 minutes: under AWAY_SUMMARY_MIN_GAP_MS -> show=false.
        e.clock.set(t0 + 10 * 60 * 1000);
        let (st, ten_min) = call(&router, Some(&me), "GET", "/me/attention/since", None).await;
        assert_eq!(st, 200);
        assert_eq!(ten_min["show"], false);
        assert_eq!(ten_min["away_ms"], 10 * 60 * 1000);

        // After 30 minutes: show=true, and reading on a second caller/device returns the same counts.
        e.clock.set(t0 + AWAY_SUMMARY_MIN_GAP_MS);
        let (st, dev_a) = call(&router, Some(&me), "GET", "/me/attention/since", None).await;
        let (st2, dev_b) = call(&router, Some(&me), "GET", "/me/attention/since", None).await;
        assert_eq!(st, 200);
        assert_eq!(st2, 200);
        assert_eq!(dev_a, dev_b);
        assert_eq!(dev_a["show"], true);
        assert_eq!(dev_a["done_count"], 1);
        assert_eq!(dev_a["new_todos_count"], 1);
        assert_eq!(dev_a["inferred_todos_count"], 1);
        assert_eq!(dev_a["new_decisions_count"], 0);

        // Dismissing on device A updates hub state for device B too.
        let (st, _) = call(&router, Some(&me), "PUT", "/me/attention/seen", None).await;
        assert_eq!(st, 200);
        let (st, after_dismiss) =
            call(&router, Some(&me), "GET", "/me/attention/since", None).await;
        assert_eq!(st, 200);
        assert_eq!(after_dismiss["show"], false);
    }
}
