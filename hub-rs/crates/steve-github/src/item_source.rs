//! GitHub repository event item-source intake policy and proposal quick-action capability (#1191).

use steve_flow::sources::{ScopeMode, ScopePatch, SourcePatch, patch_tx, scope_mode_for};
use steve_modules::item_sources::{ItemSourceProvider, SourceIntakeState, SourceOptionResult};
use steve_modules::{ApiError, ApiResult};
use steve_store::PendingLinkSpec;
use steve_types::{AttentionSpec, CandidateType, SourceDecisionOption, SourceRef};

/// Declared GitHub attention candidate types (`#1207`).
pub const CANDIDATE_REVIEW_REQUESTED: &str = "review_requested";
pub const CANDIDATE_PR_ASSIGNED: &str = "pr_assigned";
pub const CANDIDATE_ISSUE_ASSIGNED: &str = "issue_assigned";
pub const CANDIDATE_CI_FAILED_ON_MY_PR: &str = "ci_failed_on_my_pr";

/// Single owner quick action exposed on GitHub-sourced `item_proposal` cards (#1191 Decision 3).
pub const OPTION_REPO_EVENT_RECORD_ONLY: &str = "github.repo_event_record_only";

/// Scope `ext_id` written into `source_settings.scopes` for per-repo + per-event-type suppression.
pub fn repo_event_scope_ext_id(repo_full_name: &str, event_type: &str) -> String {
    format!("{repo_full_name}#{event_type}")
}

/// GitHub domain implementation of [`ItemSourceProvider`].
///
/// Only exposes `github.repo_event_record_only` (`「这个仓库的这类事件改为只记录」`), storing
/// `source_settings.scopes` entries with `ext_id = "{repo_full_name}#{event_type}"` and `mode = "record"`.
pub struct GithubItemSourceProvider;

fn is_scope_suppressed(
    r: &mut impl steve_store::Read,
    ws: &str,
    connection_id: &str,
    repo_full_name: &str,
    event_type: &str,
) -> steve_store::Result<bool> {
    if connection_id.is_empty() {
        return Ok(false);
    }
    if !repo_full_name.is_empty() && !event_type.is_empty() {
        let ext_id = repo_event_scope_ext_id(repo_full_name, event_type);
        if matches!(
            scope_mode_for(r, ws, connection_id, &ext_id)?,
            ScopeMode::Record | ScopeMode::Ignore
        ) {
            return Ok(true);
        }
    }
    if !repo_full_name.is_empty()
        && matches!(
            scope_mode_for(r, ws, connection_id, repo_full_name)?,
            ScopeMode::Record | ScopeMode::Ignore
        )
    {
        return Ok(true);
    }
    Ok(false)
}

impl ItemSourceProvider for GithubItemSourceProvider {
    fn id(&self) -> &'static str {
        "github"
    }

    fn supports(&self, source: &SourceRef) -> bool {
        matches!(source, SourceRef::GithubRepo { .. })
    }

    fn intake_mode(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<SourceIntakeState> {
        let SourceRef::GithubRepo {
            connection_id,
            repo_full_name,
            event_type,
            ..
        } = source
        else {
            return Err(ApiError::invalid("source"));
        };
        if is_scope_suppressed(w, ws, connection_id, repo_full_name, event_type)? {
            return Ok(SourceIntakeState::RecordOnly);
        }
        Ok(SourceIntakeState::Propose)
    }

    fn proposal_options(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<Vec<SourceDecisionOption>> {
        let SourceRef::GithubRepo {
            connection_id,
            repo_full_name,
            event_type,
            ..
        } = source
        else {
            return Ok(Vec::new());
        };
        if connection_id.trim().is_empty()
            || repo_full_name.trim().is_empty()
            || event_type.trim().is_empty()
        {
            return Ok(Vec::new());
        }
        if is_scope_suppressed(w, ws, connection_id, repo_full_name, event_type)? {
            return Ok(Vec::new());
        }
        Ok(vec![SourceDecisionOption {
            id: OPTION_REPO_EVENT_RECORD_ONLY.into(),
            label: steve_i18n::t!("github.intake.option.repo_event_record_only"),
            creates_item: false,
            supersedes_scope: true,
            requires_owner: true,
        }])
    }

    fn apply_option(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        actor: &str,
        source: &SourceRef,
        option_id: &str,
        now: i64,
    ) -> ApiResult<SourceOptionResult> {
        if option_id != OPTION_REPO_EVENT_RECORD_ONLY {
            return Err(ApiError::invalid("choice"));
        }
        let SourceRef::GithubRepo {
            connection_id,
            repo_full_name,
            event_type,
            ..
        } = source
        else {
            return Err(ApiError::invalid("source"));
        };
        if connection_id.trim().is_empty()
            || repo_full_name.trim().is_empty()
            || event_type.trim().is_empty()
        {
            return Err(ApiError::invalid("source"));
        }
        if !steve_store::approval::owner(w, ws, actor)? {
            return Err(ApiError::forbidden(
                "only the workspace owner can change GitHub item intake settings",
            ));
        }
        let ext_id = repo_event_scope_ext_id(repo_full_name, event_type);
        if is_scope_suppressed(w, ws, connection_id, repo_full_name, event_type)? {
            return Ok(SourceOptionResult {
                changed: false,
                supersede_scope: Some(source.scope_key()),
            });
        }
        let adapter = steve_store::Connections(w)
            .adapter_in(ws, connection_id)?
            .ok_or_else(|| ApiError::not_found("连接"))?;
        patch_tx(
            w,
            ws,
            actor,
            &adapter,
            &SourcePatch {
                paused: None,
                triage_bot: None,
                types: None,
                scopes: Some(vec![ScopePatch {
                    connection_id: connection_id.clone(),
                    ext_id: ext_id.clone(),
                    name: Some(ext_id),
                    mode: ScopeMode::Record,
                }]),
            },
            now,
        )?;
        Ok(SourceOptionResult {
            changed: true,
            supersede_scope: Some(source.scope_key()),
        })
    }

    fn on_item_materialized(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        _source: &SourceRef,
        links: &[PendingLinkSpec],
        item_id: &str,
    ) -> ApiResult<()> {
        let label = format!("建成了事项 {item_id}");
        for spec in links {
            if spec.predicate == "from" && spec.object_kind == "event" {
                steve_store::flow_repo::event_item(w, ws, &spec.object_id, item_id, &label)?;
            }
        }
        Ok(())
    }

    fn attention_spec(&self) -> Option<AttentionSpec> {
        Some(AttentionSpec {
            source_id: "github".to_owned(),
            source_label: "GitHub".to_owned(),
            candidate_types: vec![
                CandidateType {
                    id: CANDIDATE_REVIEW_REQUESTED.to_owned(),
                    label: "Review requested".to_owned(),
                    description: Some(
                        "Pull requests requesting your review; closes when you submit a review or the PR closes.".to_owned(),
                    ),
                    default_enabled: true,
                },
                CandidateType {
                    id: CANDIDATE_PR_ASSIGNED.to_owned(),
                    label: "PR assigned".to_owned(),
                    description: Some(
                        "Open pull requests assigned to you; closes when unassigned, merged, or closed.".to_owned(),
                    ),
                    default_enabled: true,
                },
                CandidateType {
                    id: CANDIDATE_ISSUE_ASSIGNED.to_owned(),
                    label: "Issue assigned".to_owned(),
                    description: Some(
                        "Open issues assigned to you; closes when unassigned or closed.".to_owned(),
                    ),
                    default_enabled: true,
                },
                CandidateType {
                    id: CANDIDATE_CI_FAILED_ON_MY_PR.to_owned(),
                    label: "CI failed on my PR".to_owned(),
                    description: Some(
                        "Failing checks on your own pull requests not managed by a Steve goal or item; closes when checks pass or the PR closes.".to_owned(),
                    ),
                    default_enabled: true,
                },
            ],
            supports_state_sync: true,
            supports_complete_upstream: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_modules::Clock as _;
    use steve_modules::testkit::{ME, TestEnv, WS};

    #[test]
    fn github_provider_only_exposes_repo_event_record_only_and_enforces_owner() {
        let env = TestEnv::new(|_| {});
        let store = env.store();
        steve_store::testkit::flow::seed_workspace(store).expect("seed");
        let conn_id =
            steve_store::testkit::flow::event_connection(store, WS, "github_pat", Some(ME), ME)
                .expect("seed connection");
        let non_owner = "usr_member";
        let provider = GithubItemSourceProvider;
        let check_src = SourceRef::GithubRepo {
            connection_id: conn_id.clone(),
            repo_id: "r1".into(),
            repo_full_name: "acme/widget".into(),
            event_type: "github.check_failed".into(),
        };
        let issue_src = SourceRef::GithubRepo {
            connection_id: conn_id,
            repo_id: "r1".into(),
            repo_full_name: "acme/widget".into(),
            event_type: "github.issue_opened".into(),
        };

        store
            .write::<_, ApiError>(|w| {
                assert_eq!(
                    provider.intake_mode(w, WS, &check_src)?,
                    SourceIntakeState::Propose
                );
                let opts = steve_i18n::with(steve_i18n::ZH_CN, || {
                    provider.proposal_options(w, WS, &check_src)
                })?;
                assert_eq!(opts.len(), 1);
                assert_eq!(opts[0].id, OPTION_REPO_EVENT_RECORD_ONLY);
                assert_eq!(opts[0].label, "这个仓库的这类事件改为只记录");
                let opts_en = steve_i18n::with(steve_i18n::EN, || {
                    provider.proposal_options(w, WS, &check_src)
                })?;
                assert_eq!(
                    opts_en[0].label,
                    "Record only for this event type in this repo"
                );
                assert!(!opts[0].creates_item);
                assert!(opts[0].supersedes_scope);
                assert!(opts[0].requires_owner);

                let forbidden = provider
                    .apply_option(
                        w,
                        WS,
                        non_owner,
                        &check_src,
                        OPTION_REPO_EVENT_RECORD_ONLY,
                        env.clock.now(),
                    )
                    .unwrap_err();
                assert_eq!(forbidden.status(), 403);

                let res = provider.apply_option(
                    w,
                    WS,
                    ME,
                    &check_src,
                    OPTION_REPO_EVENT_RECORD_ONLY,
                    env.clock.now(),
                )?;
                assert!(res.changed);
                assert_eq!(res.supersede_scope, Some(check_src.scope_key()));

                assert_eq!(
                    provider.intake_mode(w, WS, &check_src)?,
                    SourceIntakeState::RecordOnly
                );
                assert!(provider.proposal_options(w, WS, &check_src)?.is_empty());
                assert_eq!(
                    provider.intake_mode(w, WS, &issue_src)?,
                    SourceIntakeState::Propose
                );
                Ok(())
            })
            .expect("provider flow");
    }
}
