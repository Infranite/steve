//! Mail thread item-source intake policy and proposal quick-action capability (#1191).

use serde_json::json;
use steve_flow::sources::{ScopeMode as FlowScopeMode, scope_mode_for};
use steve_modules::item_sources::{ItemSourceProvider, SourceIntakeState, SourceOptionResult};
use steve_modules::{ApiError, ApiResult};
use steve_store::PendingLinkSpec;
use steve_types::{SourceDecisionOption, SourceRef};

use crate::repo;

pub const OPTION_THREAD_MUTE: &str = "mail.thread_mute";

/// Mail domain implementation of [`ItemSourceProvider`].
///
/// Only exposes `mail.thread_mute` (`「此邮件往来静音」`), updating `mail_threads.state = 'muted'`.
/// Muted threads remain eligible for workspace digests.
pub struct MailItemSourceProvider;

impl ItemSourceProvider for MailItemSourceProvider {
    fn id(&self) -> &'static str {
        "mail"
    }

    fn supports(&self, source: &SourceRef) -> bool {
        matches!(source, SourceRef::MailFolder { .. })
    }

    fn intake_mode(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<SourceIntakeState> {
        let SourceRef::MailFolder {
            connection_id,
            folder_ext_id,
            thread_id,
            ..
        } = source
        else {
            return Err(ApiError::invalid("source"));
        };
        if let Some(tid) = thread_id.as_deref().filter(|s| !s.trim().is_empty())
            && let Some(thread) = repo::thread(w, tid)?
        {
            if thread.workspace_id != ws {
                return Ok(SourceIntakeState::RecordOnly);
            }
            if thread.state == "muted" {
                return Ok(SourceIntakeState::RecordOnly);
            }
        }
        if !connection_id.is_empty() && !folder_ext_id.is_empty() {
            let mode = scope_mode_for(w, ws, connection_id, folder_ext_id)?;
            if matches!(mode, FlowScopeMode::Record | FlowScopeMode::Ignore) {
                return Ok(SourceIntakeState::RecordOnly);
            }
        }
        Ok(SourceIntakeState::Propose)
    }

    fn proposal_options(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<Vec<SourceDecisionOption>> {
        let SourceRef::MailFolder {
            thread_id: Some(tid),
            ..
        } = source
        else {
            return Ok(Vec::new());
        };
        let Some(thread) = repo::thread(w, tid)?.filter(|t| t.workspace_id == ws) else {
            return Ok(Vec::new());
        };
        if thread.state == "muted" {
            return Ok(Vec::new());
        }
        Ok(vec![SourceDecisionOption {
            id: OPTION_THREAD_MUTE.into(),
            label: steve_i18n::t!("mail.intake.option.thread_mute"),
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
        if option_id != OPTION_THREAD_MUTE {
            return Err(ApiError::invalid("choice"));
        }
        let SourceRef::MailFolder {
            thread_id: Some(tid),
            ..
        } = source
        else {
            return Err(ApiError::invalid("source"));
        };
        if !steve_store::approval::owner(w, ws, actor)? {
            return Err(ApiError::forbidden(
                "only the workspace owner can mute this email thread",
            ));
        }
        let thread = repo::thread(w, tid)?
            .filter(|t| t.workspace_id == ws)
            .ok_or_else(|| ApiError::not_found("往来"))?;
        if thread.state == "muted" {
            return Ok(SourceOptionResult {
                changed: false,
                supersede_scope: Some(source.scope_key()),
            });
        }
        repo::set_thread_state(w, &thread.id, "muted", now)?;
        w.audit(
            ws,
            actor,
            "mail_thread.patch",
            &thread.id,
            &json!({ "state": { "from": thread.state, "to": "muted" } }),
        )?;
        crate::events::emit_thread(w, ws, &thread.id);
        Ok(SourceOptionResult {
            changed: true,
            supersede_scope: Some(source.scope_key()),
        })
    }

    fn on_item_materialized(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
        links: &[PendingLinkSpec],
        item_id: &str,
    ) -> ApiResult<()> {
        let label = format!("建成了事项 {item_id}");
        for spec in links {
            if spec.predicate == "from" && spec.object_kind == "event" {
                steve_store::flow_repo::event_item(w, ws, &spec.object_id, item_id, &label)?;
            }
        }
        if let SourceRef::MailFolder {
            thread_id: Some(tid),
            ..
        } = source
        {
            crate::events::emit_thread(w, ws, tid);
        }
        Ok(())
    }
}
