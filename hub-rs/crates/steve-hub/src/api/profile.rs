//! Strictly private REST API (`/api/me/profile*`) for viewing and controlling the signed-in
//! member's derived profile (#1208).
//!
//! Security & locking invariants:
//! - Every endpoint scopes strictly to `(c.ws, c.me)` from the authenticated session; no `:user_id`
//!   path parameter exists.
//! - `GET /me/profile` runs exclusively inside `Store::read` (zero write transactions).
//! - Memory edits/deletes/proposals require `can_edit_memory` (`single-member` or `Members::is_owner`)
//!   so non-owner members cannot read or mutate the shared owner `me.md`.

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use steve_knowledge::FolderPolicy;
use steve_knowledge::ingest::{IngestItem, IngestOutcome, ingest_in};
use steve_knowledge::memory_file::{self, target_rel_path};
use steve_knowledge::profile::{
    find_me_memory_source, load_private_profile_view, refresh_member_profile_facts,
};
use steve_knowledge::synthesis;
use steve_store::base::{Level, Viewer, Visibility};
use steve_store::knowledge::{
    EntryStatus, MemoryEntries, MemoryKind, MemoryRevisions, OriginClass, SourceTrustTier,
};
use steve_store::profile::{
    ProfileFactKey, ProfileFactRow, ProfileFacts, ProfileSourceExclusions, workspace_member_count,
};
use steve_store::{Members, Read};
use steve_types::{
    CreateProfileLineRequest, PROFILE_COUNTRY_CODE_MAX_BYTES, PROFILE_DEPT_CHAIN_MAX_DEPTH,
    PROFILE_FIELD_MAX_BYTES, PROFILE_LANGUAGE_MAX_ENTRIES, PROFILE_OWNER_LINE_MAX_CHARS,
    PROFILE_OWNER_LINES_MAX, PROFILE_SYNTHESIZED_LINE_MAX_CHARS, PatchProfileFieldsRequest,
    PatchProfileLineRequest, PrivateProfileView, ProfileFactOrigin, ProfileFieldClass,
    ProfileFieldWriter, ProfileLineSection, ProfileSynthesisRefreshStatus, ProfileWorkLocation,
    RefreshProfileRequest, RefreshProfileResponse, UpdateProfileSourceExclusionRequest,
};

use super::{ApiResult, AppState, Ctx, json_body};
use crate::error::{ApiError, json_response};

const ME_REL_PATH: &str = "me.md";

fn mod_err(e: steve_modules::ApiError) -> ApiError {
    ApiError::Json(e.status(), e.to_string())
}

fn store_err(e: steve_store::StoreError) -> ApiError {
    ApiError::internal(e.to_string())
}

enum ProfileWriteErr {
    Store(steve_store::StoreError),
    Api(ApiError),
}

impl From<steve_store::StoreError> for ProfileWriteErr {
    fn from(e: steve_store::StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<ApiError> for ProfileWriteErr {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<steve_modules::ApiError> for ProfileWriteErr {
    fn from(e: steve_modules::ApiError) -> Self {
        Self::Api(mod_err(e))
    }
}

impl From<ProfileWriteErr> for ApiError {
    fn from(e: ProfileWriteErr) -> Self {
        match e {
            ProfileWriteErr::Store(err) => store_err(err),
            ProfileWriteErr::Api(err) => err,
        }
    }
}

fn unavailable() -> ApiError {
    ApiError::Json(503, "unavailable".into())
}

fn forbidden_me_edit() -> ApiError {
    ApiError::Json(
        403,
        "profile memory is restricted to the workspace owner".into(),
    )
}

fn json_ok<T: serde::Serialize>(val: &T) -> ApiResult {
    let v = serde_json::to_value(val).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json_response(200, &v))
}

fn validate_control_bytes_and_len(
    raw: &str,
    max_bytes: usize,
    field: &str,
) -> Result<String, ApiError> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ApiError::Invalid(vec![field.into()]));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes {
        return Err(ApiError::Invalid(vec![field.into()]));
    }
    Ok(trimmed.to_owned())
}

fn validate_opt_loc_field(
    opt: &Option<String>,
    max_bytes: usize,
    field: &str,
) -> Result<Option<String>, ApiError> {
    match opt {
        None => Ok(None),
        Some(raw) => {
            if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(ApiError::Invalid(vec![field.into()]));
            }
            let t = raw.trim();
            if t.is_empty() {
                return Ok(None);
            }
            if t.len() > max_bytes {
                return Err(ApiError::Invalid(vec![field.into()]));
            }
            Ok(Some(t.to_owned()))
        }
    }
}

fn validate_work_location(loc: &ProfileWorkLocation) -> Result<ProfileWorkLocation, ApiError> {
    let clean = ProfileWorkLocation {
        city: validate_opt_loc_field(&loc.city, PROFILE_FIELD_MAX_BYTES, "work_location.city")?,
        region: validate_opt_loc_field(
            &loc.region,
            PROFILE_FIELD_MAX_BYTES,
            "work_location.region",
        )?,
        country_code: validate_opt_loc_field(
            &loc.country_code,
            PROFILE_COUNTRY_CODE_MAX_BYTES,
            "work_location.country_code",
        )?,
        site: validate_opt_loc_field(&loc.site, PROFILE_FIELD_MAX_BYTES, "work_location.site")?,
    };
    if clean.is_empty() {
        return Err(ApiError::Invalid(vec!["work_location".into()]));
    }
    Ok(clean)
}

fn validate_owner_lines(items: &[String], field: &str) -> Result<Vec<String>, ApiError> {
    if items.len() > PROFILE_OWNER_LINES_MAX {
        return Err(ApiError::Invalid(vec![field.into()]));
    }
    let mut out = Vec::with_capacity(items.len());
    for raw in items {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(ApiError::Invalid(vec![field.into()]));
        }
        let t = raw.trim();
        if t.is_empty() || t.chars().count() > PROFILE_OWNER_LINE_MAX_CHARS {
            return Err(ApiError::Invalid(vec![field.into()]));
        }
        out.push(t.to_owned());
    }
    Ok(out)
}

fn can_edit_me_memory(r: &mut impl Read, ws: &str, user: &str) -> Result<bool, ApiError> {
    let count = workspace_member_count(r, ws).map_err(store_err)?;
    if count <= 1 {
        return Ok(true);
    }
    Members::new(r).is_owner(ws, user).map_err(store_err)
}

fn read_view_blocking(st: &AppState, ws: &str, me: &str) -> Result<PrivateProfileView, ApiError> {
    let m = st.modules.as_ref().ok_or_else(unavailable)?;
    let now_ms = m.clock.now();
    m.store
        .read(|r| {
            let can_edit =
                workspace_member_count(r, ws)? <= 1 || Members::new(r).is_owner(ws, me)?;
            Ok::<_, steve_modules::ApiError>(load_private_profile_view(
                r, ws, me, can_edit, now_ms,
            )?)
        })
        .map_err(mod_err)
}

fn record_field_update(class: ProfileFieldClass, writer: ProfileFieldWriter) {
    metrics::counter!(
        "steve_profile_field_updates_total",
        "class" => class.as_str(),
        "writer" => writer.as_str(),
    )
    .increment(1);
}

fn record_owner_override() {
    metrics::counter!("steve_profile_owner_overrides_total").increment(1);
}

fn section_to_kind(section: ProfileLineSection) -> MemoryKind {
    match section {
        ProfileLineSection::Overview => MemoryKind::Overview,
        ProfileLineSection::Preference => MemoryKind::Preference,
        ProfileLineSection::Rule => MemoryKind::Rule,
    }
}

/// `GET /api/me/profile`: strictly read-only derived private profile view for `(c.ws, c.me)`.
pub async fn get_profile(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let now_ms = m.clock.now();
    let view = tokio::task::spawn_blocking(move || {
        m.store.read(|r| {
            let can_edit =
                workspace_member_count(r, &ws)? <= 1 || Members::new(r).is_owner(&ws, &me)?;
            Ok::<_, steve_modules::ApiError>(load_private_profile_view(
                r, &ws, &me, can_edit, now_ms,
            )?)
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(mod_err)?;
    json_ok(&view)
}

/// `PATCH /api/me/profile/fields`: owner-explicit overrides on deterministic/computed fields plus
/// owner-written lists (`help_with`, `interests`) and optional timezone update.
pub async fn patch_fields(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: PatchProfileFieldsRequest = json_body(&b)?;
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();

    let canonical_tz: Option<Option<String>> = match req.timezone {
        None => None,
        Some(raw) => {
            if raw.trim().is_empty() {
                Some(None)
            } else {
                let iana = steve_runtime::tz::canonical_iana(&raw)
                    .map_err(|_| ApiError::Invalid(vec!["timezone".into()]))?
                    .to_owned();
                Some(Some(iana))
            }
        }
    };

    let mut updates: Vec<(ProfileFieldClass, ProfileFieldWriter)> = Vec::new();
    let mut override_count: u64 = 0;

    if let Some(tz_opt) = canonical_tz {
        let backend = st.backend.clone();
        let ws = c.ws.clone();
        let me = c.me.clone();
        tokio::task::spawn_blocking(move || backend.set_user_timezone(&ws, &me, tz_opt.as_deref()))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .map_err(ApiError::from)?;
        updates.push((ProfileFieldClass::Deterministic, ProfileFieldWriter::Owner));
    }

    let mut need_recompute = false;
    let ws = c.ws.clone();
    let me = c.me.clone();
    let store = m.store.clone();
    let (write_updates, write_overrides) =
        tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let mut updates = Vec::new();
            let mut overrides = 0u64;
            store
                .write(|w| -> Result<(), ProfileWriteErr> {
                    let mut apply_text_patch = |key: ProfileFactKey,
                                                field_name: &str,
                                                patch: Option<steve_types::ProfileTextPatch>|
                     -> Result<(), ProfileWriteErr> {
                        let Some(p) = patch else {
                            return Ok(());
                        };
                        if p.clear_override {
                            ProfileFacts(w).delete(&ws, &me, key)?;
                            updates.push((
                                ProfileFieldClass::Deterministic,
                                ProfileFieldWriter::Owner,
                            ));
                        } else {
                            let raw = p
                                .value
                                .ok_or_else(|| ApiError::Invalid(vec![field_name.into()]))?;
                            let clean = validate_control_bytes_and_len(
                                &raw,
                                PROFILE_FIELD_MAX_BYTES,
                                field_name,
                            )?;
                            let value_json = serde_json::to_string(&clean)
                                .map_err(|e| ApiError::internal(e.to_string()))?;
                            ProfileFacts(w).upsert(&ProfileFactRow {
                                workspace_id: ws.clone(),
                                user_id: me.clone(),
                                field: key,
                                origin_class: ProfileFactOrigin::OwnerExplicit,
                                value_json,
                                computed_at: now_ms,
                                sample_days: 0,
                                updated_at: now_ms,
                            })?;
                            overrides += 1;
                            updates.push((
                                ProfileFieldClass::Deterministic,
                                ProfileFieldWriter::Owner,
                            ));
                        }
                        Ok(())
                    };

                    apply_text_patch(ProfileFactKey::OverrideName, "name", req.name)?;
                    apply_text_patch(ProfileFactKey::OverrideTitle, "title", req.title)?;
                    apply_text_patch(ProfileFactKey::OverrideManager, "manager", req.manager)?;

                    if let Some(dept_patch) = req.department {
                        if dept_patch.clear_override {
                            ProfileFacts(w)
                                .delete(&ws, &me, ProfileFactKey::OverrideDepartmentChain)
                                .map_err(store_err)?;
                            updates.push((
                                ProfileFieldClass::Deterministic,
                                ProfileFieldWriter::Owner,
                            ));
                        } else {
                            let raw_chain = dept_patch
                                .chain
                                .ok_or_else(|| ApiError::Invalid(vec!["department".into()]))?;
                            if raw_chain.is_empty()
                                || raw_chain.len() > PROFILE_DEPT_CHAIN_MAX_DEPTH
                            {
                                return Err(ApiError::Invalid(vec!["department".into()]).into());
                            }
                            let mut clean_chain = Vec::with_capacity(raw_chain.len());
                            for seg in &raw_chain {
                                clean_chain.push(validate_control_bytes_and_len(
                                    seg,
                                    PROFILE_FIELD_MAX_BYTES,
                                    "department",
                                )?);
                            }
                            let value_json = serde_json::to_string(&clean_chain)
                                .map_err(|e| ApiError::internal(e.to_string()))?;
                            ProfileFacts(w)
                                .upsert(&ProfileFactRow {
                                    workspace_id: ws.clone(),
                                    user_id: me.clone(),
                                    field: ProfileFactKey::OverrideDepartmentChain,
                                    origin_class: ProfileFactOrigin::OwnerExplicit,
                                    value_json,
                                    computed_at: now_ms,
                                    sample_days: 0,
                                    updated_at: now_ms,
                                })
                                .map_err(store_err)?;
                            overrides += 1;
                            updates.push((
                                ProfileFieldClass::Deterministic,
                                ProfileFieldWriter::Owner,
                            ));
                        }
                    }

                    if let Some(loc_patch) = req.work_location {
                        if loc_patch.clear_override {
                            ProfileFacts(w)
                                .delete(&ws, &me, ProfileFactKey::OverrideWorkLocation)
                                .map_err(store_err)?;
                            updates.push((
                                ProfileFieldClass::Deterministic,
                                ProfileFieldWriter::Owner,
                            ));
                        } else {
                            let raw = loc_patch
                                .value
                                .ok_or_else(|| ApiError::Invalid(vec!["work_location".into()]))?;
                            let clean = validate_work_location(&raw)?;
                            let value_json = serde_json::to_string(&clean)
                                .map_err(|e| ApiError::internal(e.to_string()))?;
                            ProfileFacts(w)
                                .upsert(&ProfileFactRow {
                                    workspace_id: ws.clone(),
                                    user_id: me.clone(),
                                    field: ProfileFactKey::OverrideWorkLocation,
                                    origin_class: ProfileFactOrigin::OwnerExplicit,
                                    value_json,
                                    computed_at: now_ms,
                                    sample_days: 0,
                                    updated_at: now_ms,
                                })
                                .map_err(store_err)?;
                            overrides += 1;
                            updates.push((
                                ProfileFieldClass::Deterministic,
                                ProfileFieldWriter::Owner,
                            ));
                        }
                    }

                    if let Some(oh_patch) = req.online_hours {
                        if oh_patch.clear_override {
                            ProfileFacts(w)
                                .delete(&ws, &me, ProfileFactKey::OnlineHours)
                                .map_err(store_err)?;
                            need_recompute = true;
                            updates.push((ProfileFieldClass::Computed, ProfileFieldWriter::Owner));
                        } else {
                            if let Some(wd) = oh_patch.weekdays
                                && !wd.is_valid()
                            {
                                return Err(ApiError::Invalid(vec![
                                    "online_hours.weekdays".into(),
                                ])
                                .into());
                            }
                            if let Some(we) = oh_patch.weekends
                                && !we.is_valid()
                            {
                                return Err(ApiError::Invalid(vec![
                                    "online_hours.weekends".into(),
                                ])
                                .into());
                            }
                            if oh_patch.weekdays.is_none() && oh_patch.weekends.is_none() {
                                return Err(ApiError::Invalid(vec!["online_hours".into()]).into());
                            }
                            let windows = steve_types::WeeklyWindows {
                                weekdays: oh_patch.weekdays,
                                weekends: oh_patch.weekends,
                                weekday_active_days: 0,
                                weekend_active_days: 0,
                                total_active_days: 0,
                            };
                            let value_json = serde_json::to_string(&windows)
                                .map_err(|e| ApiError::internal(e.to_string()))?;
                            ProfileFacts(w)
                                .upsert(&ProfileFactRow {
                                    workspace_id: ws.clone(),
                                    user_id: me.clone(),
                                    field: ProfileFactKey::OnlineHours,
                                    origin_class: ProfileFactOrigin::OwnerExplicit,
                                    value_json,
                                    computed_at: now_ms,
                                    sample_days: 0,
                                    updated_at: now_ms,
                                })
                                .map_err(store_err)?;
                            overrides += 1;
                            updates.push((ProfileFieldClass::Computed, ProfileFieldWriter::Owner));
                        }
                    }

                    if let Some(lang_patch) = req.languages {
                        if lang_patch.clear_override {
                            ProfileFacts(w)
                                .delete(&ws, &me, ProfileFactKey::Languages)
                                .map_err(store_err)?;
                            need_recompute = true;
                            updates.push((ProfileFieldClass::Computed, ProfileFieldWriter::Owner));
                        } else {
                            let shares = lang_patch
                                .shares
                                .ok_or_else(|| ApiError::Invalid(vec!["languages".into()]))?;
                            if shares.len() > PROFILE_LANGUAGE_MAX_ENTRIES {
                                return Err(ApiError::Invalid(vec!["languages".into()]).into());
                            }
                            let mut clean = Vec::with_capacity(shares.len());
                            for s in shares {
                                let code =
                                    validate_control_bytes_and_len(&s.code, 16, "languages.code")?;
                                if s.share_pct > 100 {
                                    return Err(ApiError::Invalid(vec![
                                        "languages.share_pct".into(),
                                    ])
                                    .into());
                                }
                                clean.push(steve_types::LangShare {
                                    code,
                                    share_pct: s.share_pct,
                                    message_count: s.message_count,
                                });
                            }
                            let value_json = serde_json::to_string(&clean)
                                .map_err(|e| ApiError::internal(e.to_string()))?;
                            ProfileFacts(w)
                                .upsert(&ProfileFactRow {
                                    workspace_id: ws.clone(),
                                    user_id: me.clone(),
                                    field: ProfileFactKey::Languages,
                                    origin_class: ProfileFactOrigin::OwnerExplicit,
                                    value_json,
                                    computed_at: now_ms,
                                    sample_days: 0,
                                    updated_at: now_ms,
                                })
                                .map_err(store_err)?;
                            overrides += 1;
                            updates.push((ProfileFieldClass::Computed, ProfileFieldWriter::Owner));
                        }
                    }

                    if let Some(help_with) = req.help_with {
                        let clean = validate_owner_lines(&help_with, "help_with")?;
                        let value_json = serde_json::to_string(&clean)
                            .map_err(|e| ApiError::internal(e.to_string()))?;
                        ProfileFacts(w)
                            .upsert(&ProfileFactRow {
                                workspace_id: ws.clone(),
                                user_id: me.clone(),
                                field: ProfileFactKey::OwnerHelpWith,
                                origin_class: ProfileFactOrigin::OwnerExplicit,
                                value_json,
                                computed_at: now_ms,
                                sample_days: 0,
                                updated_at: now_ms,
                            })
                            .map_err(store_err)?;
                        updates.push((ProfileFieldClass::OwnerWritten, ProfileFieldWriter::Owner));
                    }

                    if let Some(interests) = req.interests {
                        let clean = validate_owner_lines(&interests, "interests")?;
                        let value_json = serde_json::to_string(&clean)
                            .map_err(|e| ApiError::internal(e.to_string()))?;
                        ProfileFacts(w)
                            .upsert(&ProfileFactRow {
                                workspace_id: ws.clone(),
                                user_id: me.clone(),
                                field: ProfileFactKey::OwnerInterests,
                                origin_class: ProfileFactOrigin::OwnerExplicit,
                                value_json,
                                computed_at: now_ms,
                                sample_days: 0,
                                updated_at: now_ms,
                            })
                            .map_err(store_err)?;
                        updates.push((ProfileFieldClass::OwnerWritten, ProfileFieldWriter::Owner));
                    }

                    Ok(())
                })
                .map_err(ApiError::from)?;
            if need_recompute {
                refresh_member_profile_facts(&store, &ws, &me, now_ms).map_err(mod_err)?;
            }
            Ok((updates, overrides))
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    updates.extend(write_updates);
    override_count += write_overrides;
    if override_count > 0 {
        metrics::counter!("steve_profile_owner_overrides_total").increment(override_count);
    }
    for (class, writer) in updates {
        record_field_update(class, writer);
    }
    let _ = record_owner_override;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `POST /api/me/profile/lines`: add an owner-written entry into `me.md`.
pub async fn create_line(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: CreateProfileLineRequest = json_body(&b)?;
    let text =
        validate_control_bytes_and_len(&req.text, PROFILE_SYNTHESIZED_LINE_MAX_CHARS * 4, "text")?;
    if text.chars().count() > PROFILE_SYNTHESIZED_LINE_MAX_CHARS {
        return Err(ApiError::Invalid(vec!["text".into()]));
    }
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let policy = FolderPolicy::new(crate::config::home_dir(), &st.cfg.home);
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let kind = section_to_kind(req.section);

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        m.store
            .write(|tx| -> Result<(), ProfileWriteErr> {
                if !can_edit_me_memory(tx, &ws, &me)? {
                    return Err(forbidden_me_edit().into());
                }
                if kind == MemoryKind::Overview {
                    let src =
                        memory_file::ensure_default_memory_source(tx, &policy, &ws, &me, now_ms)?;
                    let existing = MemoryEntries(tx)
                        .active_by_source_path(&src.id, ME_REL_PATH)?
                        .into_iter()
                        .find(|e| e.kind == MemoryKind::Overview);
                    if let Some(ov) = existing {
                        let viewer = Viewer::bare(&ws, &me);
                        memory_file::patch_memory_entry(
                            tx,
                            &viewer,
                            &me,
                            &ov,
                            Some(&text),
                            None,
                            None,
                            None,
                            Some(true),
                            now_ms,
                        )?;
                    } else {
                        memory_file::write_owner_overview(
                            tx,
                            &src,
                            ME_REL_PATH,
                            &text,
                            &me,
                            now_ms,
                        )?;
                    }
                } else {
                    let outcome = ingest_in(
                        tx,
                        &policy,
                        &ws,
                        &IngestItem {
                            kind,
                            subject_type: "me".to_owned(),
                            subject_id: "me".to_owned(),
                            subject_name: "Personal Context".to_owned(),
                            scope_hint: "profile".to_owned(),
                            text,
                            why: "owner_profile_write".to_owned(),
                            changes_future_behavior: true,
                            origin_class: OriginClass::OwnerExplicit,
                            source_tier: SourceTrustTier::Tier1Owner,
                            origin_kind: "profile_ui".to_owned(),
                            origin_id: me.clone(),
                            origin_label: "Profile".to_owned(),
                            episode_key: format!("profile:{ws}:{me}:{now_ms}"),
                            evidence_quote: String::new(),
                            requested_level: Level::Reasoning,
                            visibility: Visibility::Private,
                            actor: me.clone(),
                            created_by: me.clone(),
                            is_explicit_rule: kind == MemoryKind::Rule,
                            enforce_auto_ceiling: false,
                        },
                        now_ms,
                    )?;
                    if let IngestOutcome::Written { entry, .. } = outcome {
                        MemoryEntries(tx).set_metadata(
                            &entry.id,
                            entry.level,
                            &entry.visibility,
                            true,
                            now_ms,
                        )?;
                    }
                }
                record_field_update(ProfileFieldClass::Synthesized, ProfileFieldWriter::Owner);
                Ok(())
            })
            .map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `PATCH /api/me/profile/lines/{entry_id}`: edit text (sets `owner_edited` + `pinned=1`),
/// toggle pin, or confirm a provisional line on `me.md`.
pub async fn patch_line(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(entry_id): Path<String>,
    b: Bytes,
) -> ApiResult {
    let req: PatchProfileLineRequest = json_body(&b)?;
    let clean_text = match req.text {
        None => None,
        Some(raw) => {
            let t = validate_control_bytes_and_len(
                &raw,
                PROFILE_SYNTHESIZED_LINE_MAX_CHARS * 4,
                "text",
            )?;
            if t.chars().count() > PROFILE_SYNTHESIZED_LINE_MAX_CHARS {
                return Err(ApiError::Invalid(vec!["text".into()]));
            }
            Some(t)
        }
    };
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        m.store
            .write(|tx| -> Result<(), ProfileWriteErr> {
                if !can_edit_me_memory(tx, &ws, &me)? {
                    return Err(forbidden_me_edit().into());
                }
                let entry = MemoryEntries(tx)
                    .get(&entry_id)?
                    .filter(|e| {
                        e.workspace_id == ws
                            && e.rel_path == target_rel_path("me", "me")
                            && e.status != EntryStatus::Deleted
                    })
                    .ok_or_else(|| ApiError::not_found(steve_i18n::t!("hub.not_found.memory")))?;
                let viewer = Viewer::bare(&ws, &me);
                if clean_text.is_some() || req.pinned.is_some() {
                    memory_file::patch_memory_entry(
                        tx,
                        &viewer,
                        &me,
                        &entry,
                        clean_text.as_deref(),
                        None,
                        None,
                        None,
                        req.pinned,
                        now_ms,
                    )?;
                }
                if req.confirm == Some(true) {
                    memory_file::confirm_memory_entry(tx, &ws, &entry_id, now_ms)?;
                }
                record_field_update(ProfileFieldClass::Synthesized, ProfileFieldWriter::Owner);
                Ok(())
            })
            .map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `DELETE /api/me/profile/lines/{entry_id}`: remove a line from `me.md` and record its
/// permanent tombstone in `rejected_patterns`.
pub async fn delete_line(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(entry_id): Path<String>,
) -> ApiResult {
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        m.store
            .write(|tx| -> Result<(), ProfileWriteErr> {
                if !can_edit_me_memory(tx, &ws, &me)? {
                    return Err(forbidden_me_edit().into());
                }
                let entry = MemoryEntries(tx)
                    .get(&entry_id)?
                    .filter(|e| {
                        e.workspace_id == ws
                            && e.rel_path == ME_REL_PATH
                            && e.status != EntryStatus::Deleted
                    })
                    .ok_or_else(|| ApiError::not_found(steve_i18n::t!("hub.not_found.memory")))?;
                let viewer = Viewer::bare(&ws, &me);
                memory_file::delete_memory_entry(tx, &viewer, &me, &entry, now_ms)?;
                record_field_update(ProfileFieldClass::Synthesized, ProfileFieldWriter::Owner);
                Ok(())
            })
            .map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `POST /api/me/profile/proposals/{revision_id}/apply`: apply a pending revision proposal on `me.md`.
pub async fn apply_proposal(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(revision_id): Path<String>,
) -> ApiResult {
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        m.store
            .write(|tx| -> Result<(), ProfileWriteErr> {
                if !can_edit_me_memory(tx, &ws, &me)? {
                    return Err(forbidden_me_edit().into());
                }
                let rev = MemoryRevisions(tx)
                    .get(&revision_id)?
                    .filter(|r| r.workspace_id == ws && r.rel_path == ME_REL_PATH)
                    .ok_or_else(|| ApiError::not_found("revision"))?;
                memory_file::apply_proposed_revision(tx, &ws, &rev.id, &me, now_ms)?;
                record_field_update(ProfileFieldClass::Synthesized, ProfileFieldWriter::Owner);
                Ok(())
            })
            .map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `POST /api/me/profile/proposals/{revision_id}/dismiss`: dismiss a pending revision proposal on `me.md`.
pub async fn dismiss_proposal(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(revision_id): Path<String>,
) -> ApiResult {
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        m.store
            .write(|tx| -> Result<(), ProfileWriteErr> {
                if !can_edit_me_memory(tx, &ws, &me)? {
                    return Err(forbidden_me_edit().into());
                }
                let rev = MemoryRevisions(tx)
                    .get(&revision_id)?
                    .filter(|r| r.workspace_id == ws && r.rel_path == ME_REL_PATH)
                    .ok_or_else(|| ApiError::not_found("revision"))?;
                memory_file::dismiss_proposed_revision(tx, &ws, &rev.id, &me, now_ms)?;
                Ok(())
            })
            .map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `POST /api/me/profile/revisions/{revision_id}/revert`: revert an applied silent write revision on `me.md`.
pub async fn revert_revision(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Path(revision_id): Path<String>,
) -> ApiResult {
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        m.store
            .write(|tx| -> Result<(), ProfileWriteErr> {
                if !can_edit_me_memory(tx, &ws, &me)? {
                    return Err(forbidden_me_edit().into());
                }
                let rev = MemoryRevisions(tx)
                    .get(&revision_id)?
                    .filter(|r| r.workspace_id == ws && r.rel_path == ME_REL_PATH)
                    .ok_or_else(|| ApiError::not_found("revision"))?;
                memory_file::revert_revision(tx, &ws, &rev.id, &me, now_ms)?;
                record_field_update(ProfileFieldClass::Synthesized, ProfileFieldWriter::Owner);
                Ok(())
            })
            .map_err(ApiError::from)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `PUT /api/me/profile/sources`: toggle whether an activity data source feeds online-hours and
/// language computation, then refresh non-overridden computed facts.
pub async fn put_sources(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: UpdateProfileSourceExclusionRequest = json_body(&b)?;
    let source_id = validate_control_bytes_and_len(&req.source_id, 256, "source_id")?;
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let store = m.store.clone();

    tokio::task::spawn_blocking(move || {
        store
            .write(|w| {
                ProfileSourceExclusions(w).set_excluded(
                    &ws,
                    &me,
                    req.kind,
                    &source_id,
                    req.excluded,
                    now_ms,
                )
            })
            .map_err(store_err)?;
        refresh_member_profile_facts(&store, &ws, &me, now_ms).map_err(mod_err)?;
        Ok::<_, ApiError>(())
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let view = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    json_ok(&view)
}

/// `POST /api/me/profile/refresh`: recompute deterministic facts and optionally run `"update now"`
/// overview synthesis on `me.md`.
pub async fn refresh_profile(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    b: Bytes,
) -> ApiResult {
    let req: RefreshProfileRequest = if b.is_empty() {
        RefreshProfileRequest::default()
    } else {
        json_body(&b)?
    };
    let m = st.modules.as_ref().ok_or_else(unavailable)?.clone();
    let now_ms = m.clock.now();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let store = m.store.clone();

    let (facts_updated, can_edit, me_source) = tokio::task::spawn_blocking(move || {
        let updated = refresh_member_profile_facts(&store, &ws, &me, now_ms).map_err(mod_err)?;
        store
            .read(|r| {
                let can_edit =
                    workspace_member_count(r, &ws)? <= 1 || Members::new(r).is_owner(&ws, &me)?;
                let src = if req.include_synthesis && can_edit {
                    find_me_memory_source(r, &ws)?
                } else {
                    None
                };
                Ok::<_, steve_modules::ApiError>((updated, can_edit, src))
            })
            .map_err(mod_err)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    let synthesis_status = if req.include_synthesis && can_edit {
        match me_source {
            Some(src) => synthesis::refresh_overview_now(&m, &src, ME_REL_PATH, now_ms)
                .await
                .map_err(mod_err)?,
            None => ProfileSynthesisRefreshStatus::Skipped,
        }
    } else {
        ProfileSynthesisRefreshStatus::Skipped
    };

    let st_clone = st.clone();
    let ws = c.ws.clone();
    let me = c.me.clone();
    let profile = tokio::task::spawn_blocking(move || read_view_blocking(&st_clone, &ws, &me))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;

    json_ok(&RefreshProfileResponse {
        profile,
        facts_updated,
        synthesis_status,
    })
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/me/profile", get(profile::get_profile))
        .route("/me/profile/fields", patch(profile::patch_fields))
        .route("/me/profile/lines", post(profile::create_line))
        .route(
            "/me/profile/lines/{entry_id}",
            patch(profile::patch_line).delete(profile::delete_line),
        )
        .route(
            "/me/profile/proposals/{revision_id}/apply",
            post(profile::apply_proposal),
        )
        .route(
            "/me/profile/proposals/{revision_id}/dismiss",
            post(profile::dismiss_proposal),
        )
        .route(
            "/me/profile/revisions/{revision_id}/revert",
            post(profile::revert_revision),
        )
        .route("/me/profile/sources", put(profile::put_sources))
        .route("/me/profile/refresh", post(profile::refresh_profile))
}
