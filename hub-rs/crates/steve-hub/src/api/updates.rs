use super::{AppState, Ctx};
use crate::{error::ApiError, upgrades::Updates};
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::Value;
fn service(st: &AppState) -> Result<Updates, ApiError> {
    Updates::new(&st.cfg).map_err(err)
}
fn err(e: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(e.to_string())
}
fn owner(cx: &Ctx) -> Result<(), ApiError> {
    if crate::upgrades::is_instance_owner_role(cx.user.get("role").and_then(Value::as_str)) {
        Ok(())
    } else {
        Err(ApiError::Json(
            403,
            steve_i18n::t!("hub.upgrade.owner_only"),
        ))
    }
}
pub async fn status(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
) -> Result<Json<crate::upgrades::UpdateStatus>, ApiError> {
    let u = service(&st)?;
    let is_owner = owner(&cx).is_ok();
    Ok(Json(u.status_for(is_owner).map_err(err)?))
}
/// Owner only: a check spends the instance's share of GitHub's unauthenticated rate limit.
pub async fn check(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
) -> Result<Json<crate::upgrades::Check>, ApiError> {
    owner(&cx)?;
    Ok(Json(service(&st)?.check().await.map_err(err)?))
}
#[derive(Deserialize)]
pub struct Request {
    version: String,
    idempotency_key: String,
}
pub async fn request(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Json(body): Json<Request>,
) -> Result<(axum::http::StatusCode, Json<crate::upgrades::Operation>), ApiError> {
    owner(&cx)?;
    let u = service(&st)?;
    let op = u
        .request(&body.version, &body.idempotency_key, &cx.me, true)
        .map_err(err)?;
    if op.phase == "staging" {
        u.start(op.clone())
    };
    Ok((axum::http::StatusCode::ACCEPTED, Json(op)))
}
pub async fn get(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Extension(cx): Extension<Ctx>,
) -> Result<Json<crate::upgrades::Operation>, ApiError> {
    let mut op = service(&st)?.operation(&id).map_err(err)?;
    if owner(&cx).is_err() {
        op.redact_paths();
    }
    Ok(Json(op))
}
pub async fn approve(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(id): Path<String>,
) -> Result<(axum::http::StatusCode, Json<crate::upgrades::Operation>), ApiError> {
    owner(&cx)?;
    let u = service(&st)?;
    let op = u.approve(&id, &cx.me).map_err(err)?;
    u.start(op.clone());
    Ok((axum::http::StatusCode::ACCEPTED, Json(op)))
}

pub async fn reject(
    State(st): State<AppState>,
    Extension(cx): Extension<Ctx>,
    Path(id): Path<String>,
) -> Result<Json<crate::upgrades::Operation>, ApiError> {
    owner(&cx)?;
    Ok(Json(service(&st)?.reject(&id).map_err(err)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn workspace_owner_does_not_grant_instance_upgrade() {
        let mut cx = Ctx {
            user: serde_json::from_value(json!({"id":"u","role":"member"})).unwrap(),
            me: "u".into(),
            ws: "owned-workspace".into(),
            client: None,
        };
        assert!(owner(&cx).is_err());
        cx.user.insert("role".into(), json!("owner"));
        assert!(owner(&cx).is_ok());
    }

    #[tokio::test]
    async fn member_status_and_get_redact_drain_and_error_from_current_and_history() {
        use crate::bus::Bus;
        use crate::config::Config;
        use crate::upgrades::{Operation, OperationSource, runner};
        use crate::wire::{core::CoreDomain, store::StoreBackend};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().to_string();
        let cfg = Arc::new(
            Config::from_vars(&|k: &str| match k {
                "HOME" | "STEVE_HOME" => Some(home.clone()),
                "STEVE_VERSION" => Some("0.24.0".into()),
                "STEVE_WEB_DIR" => Some(dir.path().join("web").to_string_lossy().into_owned()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_FORBID_REAL_HOSTS" => Some("1".into()),
                "STEVE_NO_RESUME" => Some("1".into()),
                "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
                _ => None,
            })
            .unwrap(),
        );
        let store = steve_store::Store::open(
            dir.path().join("steve.sqlite3"),
            steve_store::FnPublisher(|_| {}),
        )
        .unwrap();
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let domain = CoreDomain::for_test(&cfg, store.clone(), &bus, None);
        let st = AppState::new(cfg, StoreBackend(store), domain, bus);

        let cur_id = "11111111-1111-4111-8111-111111111111";
        let hist_id = "22222222-2222-4222-8222-222222222222";
        let snap: crate::backup::SnapshotId =
            serde_json::from_value(json!("a".repeat(64))).unwrap();
        let current_op = Operation {
            id: cur_id.into(),
            idempotency_key: "web-upgrade:Infranite/steve:0.24.2".into(),
            version: "0.24.2".into(),
            phase: "failed".into(),
            created_at: 2_000,
            updated_at: 2_500,
            requested_by: "owner".into(),
            approved_by: Some("owner".into()),
            approved_at: Some(2_100),
            error: Some(
                "drain failed (120s); blocking: POST /api/test/hang/{id} (x2, oldest 2m), node:ST-23"
                    .into(),
            ),
            error_code: None,
            failed_phase: Some("drain".into()),
            previous: Some(format!("{home}/releases/0.24.0")),
            previous_version: Some("0.24.0".into()),
            target: Some(format!("{home}/releases/0.24.2")),
            source: OperationSource::InApp,
            runner: Some(runner::Spec {
                kind: "release_bundle".into(),
                source: "https://github.com/Infranite/steve.git".into(),
                commit: Some("deadbeef".into()),
                log: Some(format!("{home}/logs/upgrade-current.log")),
                launched_at: Some(2_200),
            }),
            backup_snapshot: Some(snap.clone()),
            progress: None,
            drain: Some(json!({
                "maintenance": true,
                "ready": false,
                "blockers": [
                    {
                        "kind": "activity",
                        "state": "http_mutation",
                        "count": 2,
                        "requests": [{"method": "POST", "route": "/api/test/hang/{id}", "started_at": 1000, "age_ms": 120_000}]
                    },
                    {
                        "kind": "node_turn",
                        "item_id": "ST-23",
                        "state": "running"
                    }
                ]
            })),
        };
        let history_op = Operation {
            id: hist_id.into(),
            idempotency_key: "web-upgrade:Infranite/steve:0.24.1".into(),
            version: "0.24.1".into(),
            phase: "failed".into(),
            created_at: 1_000,
            updated_at: 1_500,
            requested_by: "owner".into(),
            approved_by: Some("owner".into()),
            approved_at: Some(1_100),
            error: Some(
                "drain failed (120s); blocking: POST /api/old/route (1m), node:ST-11".into(),
            ),
            error_code: None,
            failed_phase: Some("drain".into()),
            previous: Some(format!("{home}/releases/0.23.9")),
            previous_version: Some("0.23.9".into()),
            target: Some(format!("{home}/releases/0.24.1")),
            source: OperationSource::InApp,
            runner: Some(runner::Spec {
                kind: "release_bundle".into(),
                source: "https://github.com/Infranite/steve.git".into(),
                commit: Some("cafebabe".into()),
                log: Some(format!("{home}/logs/upgrade-hist.log")),
                launched_at: Some(1_200),
            }),
            backup_snapshot: Some(snap),
            progress: None,
            drain: Some(json!({
                "maintenance": true,
                "ready": false,
                "blockers": [{"kind": "node_turn", "item_id": "ST-11", "state": "running"}]
            })),
        };
        let updates = service(&st).unwrap();
        updates.save(&current_op).unwrap();
        updates.save(&history_op).unwrap();

        let member_cx = Ctx {
            user: serde_json::from_value(json!({"id":"m1","role":"member"})).unwrap(),
            me: "m1".into(),
            ws: "default".into(),
            client: None,
        };
        let owner_cx = Ctx {
            user: serde_json::from_value(json!({"id":"o1","role":"owner"})).unwrap(),
            me: "o1".into(),
            ws: "default".into(),
            client: None,
        };

        let Json(member_status) = status(State(st.clone()), Extension(member_cx.clone()))
            .await
            .unwrap();
        assert!(!member_status.capability.owner);
        let cur = member_status.operation.as_ref().unwrap();
        assert_eq!(cur.id, cur_id);
        assert_eq!(cur.phase, "failed");
        assert_eq!(cur.version, "0.24.2");
        assert!(cur.drain.is_none());
        assert!(cur.error.is_none());
        assert!(cur.previous.is_none());
        assert!(cur.target.is_none());
        assert!(cur.runner.is_none());
        assert!(cur.backup_snapshot.is_none());
        assert_eq!(member_status.history.len(), 1);
        assert_eq!(member_status.history[0].id, hist_id);
        assert!(member_status.history[0].drain.is_none());
        assert!(member_status.history[0].error.is_none());
        assert!(member_status.history[0].previous.is_none());
        let status_json = serde_json::to_string(&member_status).unwrap();
        for leaked in [
            "/api/test/hang",
            "/api/old/route",
            "node:ST-23",
            "node:ST-11",
            "ST-23",
            "ST-11",
            "upgrade-current.log",
            "upgrade-hist.log",
        ] {
            assert!(
                !status_json.contains(leaked),
                "member status JSON leaked `{leaked}`: {status_json}"
            );
        }

        for op_id in [cur_id, hist_id] {
            let Json(member_op) = get(
                State(st.clone()),
                Path(op_id.into()),
                Extension(member_cx.clone()),
            )
            .await
            .unwrap();
            assert!(member_op.drain.is_none());
            assert!(member_op.error.is_none());
            assert!(member_op.previous.is_none());
            assert!(member_op.target.is_none());
            assert!(member_op.runner.is_none());
            assert!(member_op.backup_snapshot.is_none());
            let get_json = serde_json::to_string(&member_op).unwrap();
            assert!(!get_json.contains("/api/"));
            assert!(!get_json.contains("ST-23"));
            assert!(!get_json.contains("ST-11"));
        }

        let Json(owner_status) = status(State(st.clone()), Extension(owner_cx.clone()))
            .await
            .unwrap();
        assert!(owner_status.capability.owner);
        let owner_cur = owner_status.operation.as_ref().unwrap();
        assert!(owner_cur.drain.is_some());
        assert!(
            owner_cur
                .error
                .as_deref()
                .unwrap()
                .contains("POST /api/test/hang/{id}")
        );
        assert!(owner_cur.error.as_deref().unwrap().contains("node:ST-23"));
        assert!(owner_status.history[0].drain.is_some());
        assert!(
            owner_status.history[0]
                .error
                .as_deref()
                .unwrap()
                .contains("POST /api/old/route")
        );

        let Json(owner_get) = get(State(st), Path(cur_id.into()), Extension(owner_cx))
            .await
            .unwrap();
        assert!(owner_get.drain.is_some());
        assert!(
            owner_get
                .error
                .as_deref()
                .unwrap()
                .contains("POST /api/test/hang/{id}")
        );
    }

    #[test]
    fn current_versions_from_build_serializes_commit_and_channel() {
        use crate::upgrades::CurrentVersions;
        let sha = "afdc761960000000000000000000000000000000";

        let dev = serde_json::to_value(CurrentVersions::from_build(
            "0.24.2".into(),
            "0.24.2".into(),
            None,
            None,
        ))
        .unwrap();
        assert_eq!(
            dev,
            json!({"hub": "0.24.2", "web": "0.24.2", "build_commit": null})
        );
        assert!(!dev.as_object().unwrap().contains_key("build_channel"));

        let release = serde_json::to_value(CurrentVersions::from_build(
            "0.24.2".into(),
            "0.24.2".into(),
            Some(sha),
            None,
        ))
        .unwrap();
        assert_eq!(
            release,
            json!({"hub": "0.24.2", "web": "0.24.2", "build_commit": sha})
        );
        assert!(!release.as_object().unwrap().contains_key("build_channel"));

        let pre_online = serde_json::to_value(CurrentVersions::from_build(
            "0.24.2".into(),
            "0.24.2".into(),
            Some(sha),
            Some("pre-online"),
        ))
        .unwrap();
        assert_eq!(
            pre_online,
            json!({"hub": "0.24.2", "web": "0.24.2", "build_commit": sha, "build_channel": "pre-online"})
        );

        for (raw_commit, raw_channel) in [("", ""), ("   ", " \t\n ")] {
            let blank = serde_json::to_value(CurrentVersions::from_build(
                "0.24.2".into(),
                "0.24.2".into(),
                Some(raw_commit),
                Some(raw_channel),
            ))
            .unwrap();
            assert_eq!(blank["build_commit"], Value::Null);
            assert!(!blank.as_object().unwrap().contains_key("build_channel"));
        }

        let trimmed = serde_json::to_value(CurrentVersions::from_build(
            "0.24.2".into(),
            "0.24.2".into(),
            Some(&format!(" {sha} ")),
            Some(" pre-online "),
        ))
        .unwrap();
        assert_eq!(
            trimmed,
            json!({"hub": "0.24.2", "web": "0.24.2", "build_commit": sha, "build_channel": "pre-online"})
        );
    }

    #[tokio::test]
    async fn status_exposes_current_build_metadata_for_owner_and_member() {
        use crate::bus::Bus;
        use crate::config::Config;
        use crate::wire::{core::CoreDomain, store::StoreBackend};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().to_string();
        let cfg = Arc::new(
            Config::from_vars(|k: &str| match k {
                "HOME" | "STEVE_HOME" => Some(home.clone()),
                "STEVE_VERSION" => Some("0.24.2".into()),
                "STEVE_WEB_DIR" => Some(dir.path().join("web").to_string_lossy().into_owned()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_FORBID_REAL_HOSTS" => Some("1".into()),
                "STEVE_NO_RESUME" => Some("1".into()),
                "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
                _ => None,
            })
            .unwrap(),
        );
        let store = steve_store::Store::open(
            dir.path().join("steve.sqlite3"),
            steve_store::FnPublisher(|_| {}),
        )
        .unwrap();
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let domain = CoreDomain::for_test(&cfg, store.clone(), &bus, None);
        let st = AppState::new(cfg, StoreBackend(store), domain, bus);

        let expected_commit = crate::build_commit().map(str::to_owned);
        let expected_channel = crate::build_channel().map(str::to_owned);

        for (id, role) in [("o1", "owner"), ("m1", "member")] {
            let cx = Ctx {
                user: serde_json::from_value(json!({"id": id, "role": role})).unwrap(),
                me: id.into(),
                ws: "default".into(),
                client: None,
            };
            let Json(s) = status(State(st.clone()), Extension(cx)).await.unwrap();
            assert_eq!(s.current.build_commit, expected_commit);
            assert_eq!(s.current.build_channel, expected_channel);
            let v = serde_json::to_value(&s).unwrap();
            assert_eq!(
                v["current"]["build_commit"],
                serde_json::to_value(&expected_commit).unwrap()
            );
            assert_eq!(
                v["current"].as_object().unwrap().get("build_channel"),
                expected_channel.as_deref().map(|c| json!(c)).as_ref()
            );
            if role == "member" {
                assert!(v["backup"].is_null());
                assert!(v["install"]["home"].is_null());
                assert!(v["install"]["release"].is_null());
                assert!(v["install"]["repo"].is_null());
            }
        }
    }
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/updates", get(updates::status).post(updates::request))
        .route("/updates/check", post(updates::check))
        .route("/updates/{id}", get(updates::get))
        .route("/updates/{id}/approve", post(updates::approve))
        .route("/updates/{id}/reject", post(updates::reject))
}
