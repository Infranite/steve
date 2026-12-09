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
use steve_types::{
    AWAY_SUMMARY_MIN_GAP_MS, AttentionNotedBucket, AttentionSeenResponse, AttentionSinceResponse,
    AttentionSourceSettingView,
};

pub fn routes() -> Router<Modules> {
    Router::new()
        .route("/me/attention", get(list))
        .route("/me/attention/read", post(read))
        .route("/me/attention/seen", put(mark_seen))
        .route("/me/attention/since", get(since))
        .route("/me/attention/sources", get(list_sources))
        .route(
            "/me/attention/sources/{source_id}/types/{candidate_type}",
            put(update_source_type),
        )
        .route("/me/attention/noted", get(list_noted))
        .route("/me/attention/noted/dismiss", post(dismiss_noted))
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

/// `GET /api/me/attention/sources`: declared attention candidate types and this member's switches,
/// generated purely from registered [`steve_types::AttentionSpec`] entries.
async fn list_sources(
    State(m): State<Modules>,
    who: Caller,
) -> ApiResult<Json<Vec<AttentionSourceSettingView>>> {
    m.blocking(move |m| {
        let now = m.clock.now().max(0);
        m.store.read(|r| {
            steve_store::feed::member(r, &who.ws, &who.me).map_err(error)?;
            steve_modules::attention::list_source_settings(r, &m.registry, &who.ws, &who.me, now)
        })
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSourceTypeBody {
    enabled: Option<bool>,
    complete_upstream: Option<bool>,
}

/// `PUT /api/me/attention/sources/{source_id}/types/{candidate_type}`: toggles `enabled` and/or
/// opt-in `complete_upstream` write-back for one declared candidate type.
async fn update_source_type(
    State(m): State<Modules>,
    who: Caller,
    Path((source_id, candidate_type)): Path<(String, String)>,
    Body(body): Body<UpdateSourceTypeBody>,
) -> ApiResult<Json<AttentionSourceSettingView>> {
    if body.enabled.is_none() && body.complete_upstream.is_none() {
        return Err(ApiError::invalid("enabled"));
    }
    m.blocking(move |m| {
        m.store
            .read(|r| steve_store::feed::member(r, &who.ws, &who.me).map_err(error))?;
        let Some(spec) = m
            .registry
            .attention_specs()
            .into_iter()
            .find(|s| s.source_id == source_id)
        else {
            return Err(ApiError::not_found(steve_i18n::t!(
                "hub.not_found.attention_source"
            )));
        };
        let Some(ct) = spec
            .candidate_types
            .iter()
            .find(|ct| ct.id == candidate_type)
        else {
            return Err(ApiError::not_found(steve_i18n::t!(
                "hub.not_found.attention_type"
            )));
        };
        if body.complete_upstream == Some(true) && !spec.supports_complete_upstream {
            return Err(ApiError::rule(
                "source does not declare supports_complete_upstream",
            ));
        }
        let now = m.clock.now().max(0);
        m.store.write(|tx| {
            steve_store::feed::member(tx, &who.ws, &who.me).map_err(error)?;
            let existing = steve_store::attention_intake::get_type_setting(
                tx,
                &who.ws,
                &who.me,
                &source_id,
                &candidate_type,
            )?;
            let next_enabled = body
                .enabled
                .unwrap_or_else(|| existing.as_ref().map_or(ct.default_enabled, |r| r.enabled));
            let next_wb = if spec.supports_complete_upstream {
                body.complete_upstream
                    .unwrap_or_else(|| existing.as_ref().is_some_and(|r| r.complete_upstream))
            } else {
                false
            };
            steve_store::attention_intake::upsert_type_setting(
                tx,
                &who.ws,
                &who.me,
                &source_id,
                &candidate_type,
                next_enabled,
                next_wb,
                now,
            )?;
            let all = steve_modules::attention::list_source_settings(
                tx,
                &m.registry,
                &who.ws,
                &who.me,
                now,
            )?;
            all.into_iter()
                .find(|s| s.source_id == source_id)
                .ok_or_else(|| {
                    ApiError::not_found(steve_i18n::t!("hub.not_found.attention_source"))
                })
        })
    })
    .await
    .map(Json)
}

/// `GET /api/me/attention/noted`: folded "Steve noted n from <source>" buckets for this member.
async fn list_noted(
    State(m): State<Modules>,
    who: Caller,
) -> ApiResult<Json<Vec<AttentionNotedBucket>>> {
    m.blocking(move |m| {
        m.store.read(|r| {
            steve_store::feed::member(r, &who.ws, &who.me).map_err(error)?;
            Ok(steve_store::attention_intake::list_noted_buckets(
                r, &who.ws, &who.me,
            )?)
        })
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DismissNotedBody {
    source_key: String,
}

/// `POST /api/me/attention/noted/dismiss`: dismisses active folded candidates for `source_key`.
async fn dismiss_noted(
    State(m): State<Modules>,
    who: Caller,
    Body(body): Body<DismissNotedBody>,
) -> ApiResult<Json<Value>> {
    let source_key = body.source_key.trim().to_owned();
    if source_key.is_empty() {
        return Err(ApiError::invalid("source_key"));
    }
    m.blocking(move |m| {
        let now = m.clock.now().max(0);
        let dismissed = m.store.write(|tx| {
            steve_store::feed::member(tx, &who.ws, &who.me).map_err(error)?;
            Ok::<_, ApiError>(steve_store::attention_intake::dismiss_noted_bucket(
                tx,
                &who.ws,
                &who.me,
                &source_key,
                now,
            )?)
        })?;
        Ok(Json(json!({ "ok": true, "dismissed": dismissed })))
    })
    .await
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
                    origin: steve_types::TodoOrigin::requested_owner(),
                    writer: ME,
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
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
                    origin: steve_types::TodoOrigin::inferred(steve_types::SourceRef::FlowSource {
                        connection_id: None,
                        source: "digest".into(),
                        scope_ext_id: Some("space:s1".into()),
                    }),
                    writer: "bot_digest",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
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

    #[tokio::test]
    async fn attention_sources_noted_conformance_record_only_and_act_rate_review() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use steve_modules::attention::{evaluate_attention_act_rates, submit_owner_todo_in_tx};
        use steve_modules::item_sources::{
            ItemSourceProvider, SourceIntakeState, SourceOptionResult,
        };
        use steve_store::attention_intake;
        use steve_store::digest::Todos;
        use steve_types::{
            ATTENTION_TYPE_REVIEW_SUBJECT_TYPE, AUTO_OUTPUT_REVIEW_MIN_SAMPLES, AttentionCandidate,
            AttentionRecordReason, AttentionSpec, AttentionSubmitOutcome, CandidateKind,
            CandidateType, SourceDecisionOption, SourceRef, UpstreamState,
        };

        struct StubProvider {
            record_only: Arc<AtomicBool>,
            supports_wb: Arc<AtomicBool>,
            wb_calls: Arc<AtomicUsize>,
        }
        impl ItemSourceProvider for StubProvider {
            fn id(&self) -> &'static str {
                "stub_tracker"
            }
            fn supports(&self, source: &SourceRef) -> bool {
                matches!(source, SourceRef::FlowSource { source, .. } if source == "stub_tracker")
            }
            fn intake_mode(
                &self,
                _: &mut steve_store::W<'_>,
                _: &str,
                _: &SourceRef,
            ) -> ApiResult<SourceIntakeState> {
                Ok(if self.record_only.load(Ordering::SeqCst) {
                    SourceIntakeState::RecordOnly
                } else {
                    SourceIntakeState::Propose
                })
            }
            fn proposal_options(
                &self,
                _: &mut steve_store::W<'_>,
                _: &str,
                _: &SourceRef,
            ) -> ApiResult<Vec<SourceDecisionOption>> {
                Ok(Vec::new())
            }
            fn apply_option(
                &self,
                _: &mut steve_store::W<'_>,
                _: &str,
                _: &str,
                _: &SourceRef,
                _: &str,
                _: i64,
            ) -> ApiResult<SourceOptionResult> {
                Ok(SourceOptionResult::default())
            }
            fn attention_spec(&self) -> Option<AttentionSpec> {
                Some(AttentionSpec {
                    source_id: "stub_tracker".into(),
                    source_label: "Stub Tracker".into(),
                    candidate_types: vec![CandidateType {
                        id: "task_assigned".into(),
                        label: "Task assigned".into(),
                        description: None,
                        default_enabled: true,
                    }],
                    supports_state_sync: true,
                    supports_complete_upstream: self.supports_wb.load(Ordering::SeqCst),
                })
            }
            fn complete_upstream(
                &self,
                _: &str,
                _: &SourceRef,
                _: &str,
                _: &str,
            ) -> ApiResult<bool> {
                self.wb_calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }
        }

        let record_only = Arc::new(AtomicBool::new(false));
        let supports_wb = Arc::new(AtomicBool::new(false));
        let wb_calls = Arc::new(AtomicUsize::new(0));
        let ro_c = record_only.clone();
        let wb_c = supports_wb.clone();
        let cnt_c = wb_calls.clone();

        let e = TestEnv::new(move |reg| {
            reg.item_source(Box::new(StubProvider {
                record_only: ro_c,
                supports_wb: wb_c,
                wb_calls: cnt_c,
            }));
        });
        let router = routes().with_state(e.modules.clone());
        let me = caller(WS, ME);
        let t0 = 1_760_000_000_000_i64;
        e.clock.set(t0);

        let src = SourceRef::FlowSource {
            connection_id: Some("conn_stub".into()),
            source: "stub_tracker".into(),
            scope_ext_id: Some("board_1".into()),
        };
        let mk = |dk: &str, kind: CandidateKind, upstream: UpstreamState| AttentionCandidate {
            source: src.clone(),
            dedupe_key: dk.into(),
            candidate_type: "task_assigned".into(),
            kind,
            title: format!("Task {dk}"),
            owner_user_id: ME.into(),
            requester: None,
            due: None,
            upstream,
            link: Some("https://example.test/t/1".into()),
            link_label: Some("T-1".into()),
            closed_label: Some("Stub Tracker".into()),
            inferred_kind: None,
        };

        // 1. Settings list generated from AttentionSpec; unsupported write-back rejected 400; unknown 404.
        let (st, list) = call(&router, Some(&me), "GET", "/me/attention/sources", None).await;
        assert_eq!(st, 200);
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["source_id"], "stub_tracker");
        let (bad_wb, _) = call(
            &router,
            Some(&me),
            "PUT",
            "/me/attention/sources/stub_tracker/types/task_assigned",
            Some(&json!({"complete_upstream": true})),
        )
        .await;
        assert_eq!(bad_wb, 400);
        let (missing, _) = call(
            &router,
            Some(&me),
            "PUT",
            "/me/attention/sources/stub_tracker/types/no_such",
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(missing, 404);

        // 2. Real-gate conformance #1 (dedupe), #2 (upstream Done closes), #3 (reopen detaches).
        let id1 = e
            .store()
            .write(|w| {
                match submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("k1", CandidateKind::OwnerTodo, UpstreamState::Open),
                    t0,
                )? {
                    AttentionSubmitOutcome::Created { todo_id } => {
                        Ok::<_, steve_modules::ApiError>(todo_id)
                    }
                    other => panic!("expected Created: {other:?}"),
                }
            })
            .unwrap();
        let dup = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("k1", CandidateKind::OwnerTodo, UpstreamState::Open),
                    t0 + 1,
                )
            })
            .unwrap();
        assert_eq!(
            dup,
            AttentionSubmitOutcome::Deduped {
                todo_id: Some(id1.clone())
            }
        );
        let closed = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("k1", CandidateKind::OwnerTodo, UpstreamState::Done),
                    t0 + 2,
                )
            })
            .unwrap();
        assert_eq!(
            closed,
            AttentionSubmitOutcome::Closed {
                todo_id: id1.clone(),
                state: "done".into()
            }
        );
        let row = e.store().read(|r| Todos(r).get(WS, &id1)).unwrap().unwrap();
        assert_eq!(row.writer, "source:conn_stub");
        let (_, _, wb_reopen) = e
            .store()
            .write(|w| {
                steve_digest::api::set_todo_state_with_registry(
                    w,
                    Some(&e.modules.registry),
                    WS,
                    ME,
                    ME,
                    &id1,
                    "open",
                    None,
                    None,
                    "you",
                    t0 + 3,
                )
            })
            .unwrap();
        assert!(wb_reopen.is_none());
        let detached = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("k1", CandidateKind::OwnerTodo, UpstreamState::Done),
                    t0 + 4,
                )
            })
            .unwrap();
        assert_eq!(
            detached,
            AttentionSubmitOutcome::Detached {
                todo_id: id1.clone()
            }
        );
        let row2 = e.store().read(|r| Todos(r).get(WS, &id1)).unwrap().unwrap();
        assert_eq!(row2.state, "open");
        assert!(row2.sync_detached);

        // 3. Real-gate conformance #4 (write-back ONLY when declared AND opted in).
        supports_wb.store(true, Ordering::SeqCst);
        let (_, _, wb_off) = e
            .store()
            .write(|w| {
                steve_digest::api::set_todo_state_with_registry(
                    w,
                    Some(&e.modules.registry),
                    WS,
                    ME,
                    ME,
                    &id1,
                    "done",
                    None,
                    None,
                    "you",
                    t0 + 5,
                )
            })
            .unwrap();
        assert!(wb_off.is_none(), "opt-in switch is off");
        assert_eq!(wb_calls.load(Ordering::SeqCst), 0, "opt-in switch is off");

        let (ok_wb, updated) = call(
            &router,
            Some(&me),
            "PUT",
            "/me/attention/sources/stub_tracker/types/task_assigned",
            Some(&json!({"complete_upstream": true})),
        )
        .await;
        assert_eq!(ok_wb, 200);
        assert_eq!(updated["candidate_types"][0]["complete_upstream"], true);
        let id2 = e
            .store()
            .write(|w| {
                match submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("k2", CandidateKind::OwnerTodo, UpstreamState::Open),
                    t0 + 6,
                )? {
                    AttentionSubmitOutcome::Created { todo_id } => {
                        Ok::<_, steve_modules::ApiError>(todo_id)
                    }
                    other => panic!("{other:?}"),
                }
            })
            .unwrap();
        let (_, _, wb_on) = e
            .store()
            .write(|w| {
                steve_digest::api::set_todo_state_with_registry(
                    w,
                    Some(&e.modules.registry),
                    WS,
                    ME,
                    ME,
                    &id2,
                    "done",
                    None,
                    None,
                    "you",
                    t0 + 7,
                )
            })
            .unwrap();
        let wb_on = wb_on.expect("declared + opted in must return pending write-back");
        assert!(steve_modules::attention::dispatch_upstream_write_back(
            &e.modules.registry,
            &wb_on,
        ));
        assert_eq!(wb_calls.load(Ordering::SeqCst), 1, "declared + opted in");

        // 4. Record-only source records every kind (OwnerTodo + Fyi).
        record_only.store(true, Ordering::SeqCst);
        for kind in [CandidateKind::OwnerTodo, CandidateKind::Fyi] {
            let res = e
                .store()
                .write(|w| {
                    submit_owner_todo_in_tx(
                        w,
                        &e.modules.registry,
                        WS,
                        &mk("ro_key", kind, UpstreamState::Open),
                        t0 + 8,
                    )
                })
                .unwrap();
            assert_eq!(
                res,
                AttentionSubmitOutcome::Recorded {
                    reason: AttentionRecordReason::RecordOnlySource
                }
            );
        }
        record_only.store(false, Ordering::SeqCst);

        // 5. Hourly cap folds excess into GET /me/attention/noted and dismiss clears it.
        for idx in 3..=7 {
            let _ = e
                .store()
                .write(|w| {
                    submit_owner_todo_in_tx(
                        w,
                        &e.modules.registry,
                        WS,
                        &mk(
                            &format!("k{idx}"),
                            CandidateKind::OwnerTodo,
                            UpstreamState::Open,
                        ),
                        t0 + 10 + idx,
                    )
                })
                .unwrap();
        }
        let (st, noted) = call(&router, Some(&me), "GET", "/me/attention/noted", None).await;
        assert_eq!(st, 200);
        assert_eq!(noted[0]["count"], 2);
        let (st, dis) = call(
            &router,
            Some(&me),
            "POST",
            "/me/attention/noted/dismiss",
            Some(&json!({"source_key": "conn_stub"})),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(dis["dismissed"], 2);
        let (_, noted_after) = call(&router, Some(&me), "GET", "/me/attention/noted", None).await;
        assert_eq!(noted_after.as_array().unwrap().len(), 0);

        // 6. Low act-rate (<10% over 14d): create 20 unacted samples later so 2/25 = 8% < 10%.
        let later = t0 + 2 * 3_600_000;
        for batch in 0..4 {
            let bt = later + batch * 2 * 3_600_000;
            for j in 0..AUTO_OUTPUT_REVIEW_MIN_SAMPLES {
                let dk = format!("low_{batch}_{j}");
                let _ = e
                    .store()
                    .write(|w| {
                        submit_owner_todo_in_tx(
                            w,
                            &e.modules.registry,
                            WS,
                            &mk(&dk, CandidateKind::OwnerTodo, UpstreamState::Open),
                            bt + j as i64,
                        )
                    })
                    .unwrap();
            }
        }
        let eval_now = later + 10 * 3_600_000;
        let opened = e
            .store()
            .write(|w| evaluate_attention_act_rates(w, &e.modules.registry, WS, ME, eval_now))
            .unwrap();
        assert_eq!(
            opened.len(),
            1,
            "must open exactly one review decision card"
        );
        let dec = e
            .store()
            .read(|r| steve_store::DecisionRows(r).get(&opened[0]))
            .unwrap()
            .unwrap();
        assert_eq!(dec.subject_type, ATTENTION_TYPE_REVIEW_SUBJECT_TYPE);
        let opened_again = e
            .store()
            .write(|w| {
                evaluate_attention_act_rates(w, &e.modules.registry, WS, ME, eval_now + 1000)
            })
            .unwrap();
        assert!(
            opened_again.is_empty(),
            "must not duplicate open review card"
        );
        assert!(
            e.store()
                .read(|r| attention_intake::count_recorded_by_reason(r, WS, ME, "record_only"))
                .unwrap()
                >= 2
        );

        // P1-1: AttentionTypeReviewDecisions::expire writes state='expired' cleanly under CHECK.
        e.store()
            .write(|w| {
                use steve_modules::decisions::DecisionHandler;
                steve_modules::attention::AttentionTypeReviewDecisions.expire(w, &dec)
            })
            .unwrap();
        let expired_row = e
            .store()
            .read(|r| attention_intake::get_type_review_by_decision(r, WS, &dec.id))
            .unwrap()
            .expect("review row");
        assert_eq!(expired_row.state, "expired");
    }

    #[tokio::test]
    async fn r2_p1_regressions_closed_label_capped_dedupe_cooldown_edits_and_writeback() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use steve_modules::ApiResult;
        use steve_modules::attention::{
            dispatch_upstream_write_back, evaluate_attention_act_rates, sanitize_candidate_link,
            submit_owner_todo_in_tx,
        };
        use steve_modules::item_sources::{
            ItemSourceProvider, SourceIntakeState, SourceOptionResult,
        };
        use steve_modules::testkit::{ME, TestEnv, WS};
        use steve_store::attention_intake;
        use steve_store::digest::Todos;
        use steve_types::{
            AUTO_OUTPUT_REVIEW_MIN_SAMPLES, AUTO_OUTPUT_REVIEW_WINDOW_MS, AttentionCandidate,
            AttentionRecordReason, AttentionSpec, AttentionSubmitOutcome, CandidateKind,
            CandidateType, INFERRED_TODO_PER_SOURCE_PER_HOUR, SourceDecisionOption, SourceRef,
            TodoDue, UpstreamState,
        };

        struct FailingWbProvider {
            store_slot: Arc<std::sync::OnceLock<steve_store::Store>>,
            fail: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }
        impl ItemSourceProvider for FailingWbProvider {
            fn id(&self) -> &'static str {
                "fail_tracker"
            }
            fn supports(&self, s: &SourceRef) -> bool {
                matches!(s, SourceRef::FlowSource { source, .. } if source == "fail_tracker")
            }
            fn intake_mode(
                &self,
                _: &mut steve_store::W<'_>,
                _: &str,
                _: &SourceRef,
            ) -> ApiResult<SourceIntakeState> {
                Ok(SourceIntakeState::Propose)
            }
            fn proposal_options(
                &self,
                _: &mut steve_store::W<'_>,
                _: &str,
                _: &SourceRef,
            ) -> ApiResult<Vec<SourceDecisionOption>> {
                Ok(Vec::new())
            }
            fn apply_option(
                &self,
                _: &mut steve_store::W<'_>,
                _: &str,
                _: &str,
                _: &SourceRef,
                _: &str,
                _: i64,
            ) -> ApiResult<SourceOptionResult> {
                Ok(SourceOptionResult::default())
            }
            fn attention_spec(&self) -> Option<AttentionSpec> {
                Some(AttentionSpec {
                    source_id: "fail_tracker".into(),
                    source_label: "Fail Tracker".into(),
                    candidate_types: vec![CandidateType {
                        id: "task".into(),
                        label: "Task".into(),
                        description: None,
                        default_enabled: true,
                    }],
                    supports_state_sync: true,
                    supports_complete_upstream: true,
                })
            }
            fn complete_upstream(
                &self,
                ws: &str,
                _: &SourceRef,
                _: &str,
                _: &str,
            ) -> ApiResult<bool> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(st) = self.store_slot.get() {
                    // Proves the caller is NOT holding the SQLite write transaction lock.
                    let _ = st.write(|w| {
                        let _ = attention_intake::list_type_settings(w, ws, ME)?;
                        Ok::<_, steve_store::StoreError>(())
                    });
                }
                if self.fail.load(Ordering::SeqCst) {
                    return Err(ApiError::Internal("upstream 503".into()));
                }
                Ok(true)
            }
        }

        let store_slot = Arc::new(std::sync::OnceLock::new());
        let fail = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let slot_c = store_slot.clone();
        let fail_c = fail.clone();
        let calls_c = calls.clone();
        let e = TestEnv::new(move |reg| {
            reg.item_source(Box::new(FailingWbProvider {
                store_slot: slot_c,
                fail: fail_c,
                calls: calls_c,
            }));
        });
        let _ = store_slot.set(e.store().clone());
        steve_store::testkit::flow::seed_workspace(e.store()).unwrap();

        let mk =
            |dk: &str, title: &str, up: UpstreamState, link: Option<&str>| AttentionCandidate {
                source: SourceRef::FlowSource {
                    connection_id: Some("conn_ft".into()),
                    source: "fail_tracker".into(),
                    scope_ext_id: Some("proj/a".into()),
                },
                dedupe_key: dk.into(),
                candidate_type: "task".into(),
                kind: CandidateKind::OwnerTodo,
                title: title.into(),
                owner_user_id: ME.into(),
                requester: Some("alice".into()),
                due: Some(TodoDue::Date("2026-12-20".into())),
                upstream: up,
                link: link.map(str::to_owned),
                link_label: Some("FT-1".into()),
                closed_label: Some("GitHub".into()),
                inferred_kind: None,
            };
        let t0 = 1_760_000_000_000_i64;

        // P2: sanitize_candidate_link strips javascript:/data: and normalizes uppercase HTTPS://.
        assert_eq!(
            sanitize_candidate_link(Some("HTTPS://example.com/Path")),
            Some("https://example.com/Path".into())
        );
        assert_eq!(
            sanitize_candidate_link(Some("#/items/ST-1")),
            Some("#/items/ST-1".into())
        );
        assert_eq!(sanitize_candidate_link(Some("javascript:alert(1)")), None);
        assert_eq!(sanitize_candidate_link(Some("data:text/html,hi")), None);

        // P2: non-member rejected BEFORE logging Fyi rows.
        let mut outsider = mk("out1", "Spy", UpstreamState::Open, None);
        outsider.owner_user_id = "usr_outsider".into();
        outsider.kind = CandidateKind::Fyi;
        let outsider_err = e
            .store()
            .write(|w| submit_owner_todo_in_tx(w, &e.modules.registry, WS, &outsider, t0))
            .expect_err("non-member Fyi must be refused");
        assert!(matches!(outsider_err, ApiError::Forbidden(_)));
        assert_eq!(
            e.store()
                .read(|r| attention_intake::count_recorded_by_reason(r, WS, "usr_outsider", "fyi"))
                .unwrap(),
            0
        );

        // P1-2: Open insert persists closed_label = None; manual done keeps closed_label = None
        // even when upstream later reports Done.
        let todo_id = e
            .store()
            .write(|w| {
                match submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk(
                        "t1",
                        "Initial title",
                        UpstreamState::Open,
                        Some("HTTPS://example.com/1"),
                    ),
                    t0,
                )? {
                    AttentionSubmitOutcome::Created { todo_id } => Ok::<_, ApiError>(todo_id),
                    other => panic!("{other:?}"),
                }
            })
            .unwrap();
        let inserted = e
            .store()
            .read(|r| Todos(r).get(WS, &todo_id))
            .unwrap()
            .unwrap();
        assert_eq!(inserted.source_closed_label, None);
        assert_eq!(
            inserted.source_link.as_deref(),
            Some("https://example.com/1")
        );

        // P1-8: Unchanged upstream open poll skips UPDATE (`updated` does not move).
        e.store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk(
                        "t1",
                        "Initial title",
                        UpstreamState::Open,
                        Some("https://example.com/1"),
                    ),
                    t0 + 10_000,
                )
            })
            .unwrap();
        let after_noop = e
            .store()
            .read(|r| Todos(r).get(WS, &todo_id))
            .unwrap()
            .unwrap();
        assert_eq!(
            after_noop.updated, t0,
            "unchanged poll must not bump updated"
        );

        // P1-8: Owner edit sets writer away from `source:*`; upstream open poll preserves owner text/due.
        e.store()
            .write(|w| {
                let mut f = after_noop.fields.clone();
                f.text = "Owner custom title".into();
                f.due_date = Some("2026-12-31".into());
                Todos(w).change_fields(WS, &todo_id, &f, t0 + 20_000)?;
                Todos(w).set_writer(WS, &todo_id, ME, t0 + 20_000)?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        e.store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk(
                        "t1",
                        "Upstream renamed",
                        UpstreamState::Open,
                        Some("https://example.com/1"),
                    ),
                    t0 + 30_000,
                )
            })
            .unwrap();
        let after_edit_poll = e
            .store()
            .read(|r| Todos(r).get(WS, &todo_id))
            .unwrap()
            .unwrap();
        assert_eq!(after_edit_poll.fields.text, "Owner custom title");
        assert_eq!(
            after_edit_poll.fields.due_date.as_deref(),
            Some("2026-12-31")
        );
        assert_eq!(after_edit_poll.updated, t0 + 20_000);

        // P1-6: Failing upstream write-back does NOT roll back owner's local `done`.
        e.store()
            .write(|w| {
                attention_intake::upsert_type_setting(
                    w,
                    WS,
                    ME,
                    "fail_tracker",
                    "task",
                    true,
                    true,
                    t0 + 31_000,
                )
            })
            .unwrap();
        let (_, _, pending) = e
            .store()
            .write(|w| {
                steve_digest::api::set_todo_state_with_registry(
                    w,
                    Some(&e.modules.registry),
                    WS,
                    ME,
                    ME,
                    &todo_id,
                    "done",
                    None,
                    None,
                    "you",
                    t0 + 32_000,
                )
            })
            .unwrap();
        let pending = pending.expect("write-back should be pending");
        assert!(!dispatch_upstream_write_back(&e.modules.registry, &pending));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let done_row = e
            .store()
            .read(|r| Todos(r).get(WS, &todo_id))
            .unwrap()
            .unwrap();
        assert_eq!(done_row.state, "done");
        assert_eq!(done_row.writer, ME);
        assert_eq!(done_row.source_closed_label, None);

        // Upstream Done after manual check-off MUST NOT stamp `source_closed_label`.
        e.store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("t1", "Upstream renamed", UpstreamState::Done, None),
                    t0 + 33_000,
                )
            })
            .unwrap();
        let still_manual = e
            .store()
            .read(|r| Todos(r).get(WS, &todo_id))
            .unwrap()
            .unwrap();
        assert_eq!(still_manual.writer, ME);
        assert_eq!(still_manual.source_closed_label, None);

        // P1-3: Upstream Done with NO prior open/capped row skips noisy log insertion.
        let closed_new = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("never_seen", "Old PR", UpstreamState::Done, None),
                    t0 + 34_000,
                )
            })
            .unwrap();
        assert_eq!(
            closed_new,
            AttentionSubmitOutcome::Recorded {
                reason: AttentionRecordReason::UpstreamAlreadyClosed
            }
        );
        assert_eq!(
            e.store()
                .read(|r| attention_intake::count_recorded_by_reason(
                    r,
                    WS,
                    ME,
                    "upstream_already_closed"
                ))
                .unwrap(),
            0
        );

        // P1-3: Fill hourly cap, repeat same capped dedupe_key -> count stays 1; upstream Done dismisses it.
        for i in 1..INFERRED_TODO_PER_SOURCE_PER_HOUR {
            let dk = format!("fill_{i}");
            let _ = e
                .store()
                .write(|w| {
                    submit_owner_todo_in_tx(
                        w,
                        &e.modules.registry,
                        WS,
                        &mk(&dk, &dk, UpstreamState::Open, None),
                        t0 + 40_000 + i as i64,
                    )
                })
                .unwrap();
        }
        for poll in 0..3 {
            let out = e
                .store()
                .write(|w| {
                    submit_owner_todo_in_tx(
                        w,
                        &e.modules.registry,
                        WS,
                        &mk(
                            "cap_a",
                            &format!("Capped A v{poll}"),
                            UpstreamState::Open,
                            None,
                        ),
                        t0 + 50_000 + poll,
                    )
                })
                .unwrap();
            assert_eq!(
                out,
                AttentionSubmitOutcome::Capped {
                    source_key: "conn_ft".into(),
                    count: 1
                }
            );
        }
        // Create a second capped item that will be created later after the hourly window passes.
        let _ = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("cap_b", "Capped B", UpstreamState::Open, None),
                    t0 + 50_010,
                )
            })
            .unwrap();
        assert_eq!(
            e.store()
                .read(|r| attention_intake::count_active_noted_for_connection(r, WS, ME, "conn_ft"))
                .unwrap(),
            2
        );
        // Closing cap_a upstream dismisses its active capped row.
        let _ = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("cap_a", "Capped A", UpstreamState::Done, None),
                    t0 + 50_020,
                )
            })
            .unwrap();
        assert_eq!(
            e.store()
                .read(|r| attention_intake::count_active_noted_for_connection(r, WS, ME, "conn_ft"))
                .unwrap(),
            1
        );
        // Creating cap_b after the hourly window dismisses cap_b's active capped row.
        let after_hour = t0 + 2 * 3_600_000;
        let created_b = e
            .store()
            .write(|w| {
                submit_owner_todo_in_tx(
                    w,
                    &e.modules.registry,
                    WS,
                    &mk("cap_b", "Capped B", UpstreamState::Open, None),
                    after_hour,
                )
            })
            .unwrap();
        assert!(matches!(created_b, AttentionSubmitOutcome::Created { .. }));
        assert_eq!(
            e.store()
                .read(|r| attention_intake::count_active_noted_for_connection(r, WS, ME, "conn_ft"))
                .unwrap(),
            0
        );

        // P1-4 & P1-7: Periodic maintenance opens review card; hanging 13 days then keeping on day 14
        // suppresses reopening on day 15 (cooldown uses updated_at, not created_at).
        let day_ms = 24 * 60 * 60 * 1000_i64;
        let base = after_hour + 2 * day_ms;
        for batch in 0..3 {
            let bt = base + batch * 2 * 3_600_000;
            for j in 0..AUTO_OUTPUT_REVIEW_MIN_SAMPLES {
                let dk = format!("m_{batch}_{j}");
                let _ = e
                    .store()
                    .write(|w| {
                        submit_owner_todo_in_tx(
                            w,
                            &e.modules.registry,
                            WS,
                            &mk(&dk, &dk, UpstreamState::Open, None),
                            bt + j as i64,
                        )
                    })
                    .unwrap();
            }
        }
        let (opened_count, _) =
            steve_digest::job::run_attention_maintenance(&e.modules, WS, base + 12 * 3_600_000)
                .unwrap();
        assert_eq!(opened_count, 1);
        // Answer "kept" 14 days after creation -> day 15 must still be inside cooldown window.
        let keep_at = base + AUTO_OUTPUT_REVIEW_WINDOW_MS;
        let review_dec = e
            .store()
            .read(|r| {
                steve_store::decision_repo::open_for_type(
                    r,
                    WS,
                    steve_types::ATTENTION_TYPE_REVIEW_SUBJECT_TYPE,
                )
            })
            .unwrap()
            .into_iter()
            .next()
            .expect("open attention_type_review decision");
        let review_id = review_dec.subject_id;
        e.store()
            .write(|w| attention_intake::set_type_review_state(w, WS, &review_id, "kept", keep_at))
            .unwrap();
        // Add fresh low-act samples near day 15 so act-rate qualifies, then verify cooldown holds.
        let day15 = base + 15 * day_ms;
        for j in 0..AUTO_OUTPUT_REVIEW_MIN_SAMPLES {
            let dk = format!("d15_{j}");
            let _ = e
                .store()
                .write(|w| {
                    submit_owner_todo_in_tx(
                        w,
                        &e.modules.registry,
                        WS,
                        &mk(&dk, &dk, UpstreamState::Open, None),
                        day15 - 3_600_000 + j as i64,
                    )
                })
                .unwrap();
        }
        let reopened_day15 = e
            .store()
            .write(|w| evaluate_attention_act_rates(w, &e.modules.registry, WS, ME, day15))
            .unwrap();
        assert!(
            reopened_day15.is_empty(),
            "review kept on day 14 must NOT reopen on day 15"
        );
        // P1-3: Retention prune removes old historical rows past CANDIDATE_LOG_RETENTION_MS.
        let far_future = base + attention_intake::CANDIDATE_LOG_RETENTION_MS + 5 * day_ms;
        let (_, pruned) =
            steve_digest::job::run_attention_maintenance(&e.modules, WS, far_future).unwrap();
        assert!(pruned > 0, "old candidate log rows must be pruned");
    }
}
