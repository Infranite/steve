//! Channel space item-source intake policy and proposal quick-action capability contract (#1191).

use steve_modules::item_sources::{ItemSourceProvider, SourceIntakeState, SourceOptionResult};
use steve_modules::{ApiError, ApiResult};
use steve_store::PendingLinkSpec;
use steve_store::base::Viewer;
use steve_types::{ItemIntakeMode, ParticipationMode, SourceDecisionOption, SourceRef};

use crate::channel::SpaceKind;
use crate::spaces::{self, Attention};

pub const OPTION_SPACE_RECORD_ONLY: &str = "channel.space_record_only";
pub const OPTION_SPACE_DIRECT_ITEMS: &str = "channel.space_direct_items";

/// Channel domain implementation of [`ItemSourceProvider`], reading and updating existing
/// `space_settings` / `space_prefs` rather than maintaining any parallel policy table.
pub struct ChannelItemSourceProvider;

impl ItemSourceProvider for ChannelItemSourceProvider {
    fn id(&self) -> &'static str {
        "channels"
    }

    fn supports(&self, source: &SourceRef) -> bool {
        matches!(source, SourceRef::ChannelSpace { .. })
    }

    fn intake_mode(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<SourceIntakeState> {
        let SourceRef::ChannelSpace { space_id, .. } = source else {
            return Err(ApiError::invalid("source"));
        };
        let Some(space) = steve_store::channel_spaces::rows::get_in_workspace(w, ws, space_id)?
        else {
            return Ok(SourceIntakeState::RecordOnly);
        };
        if space.status != "active" {
            return Ok(SourceIntakeState::RecordOnly);
        }
        let set = match spaces::settings(w, space_id) {
            Ok(set) => set,
            Err(ApiError::NotFound(_)) => return Ok(SourceIntakeState::RecordOnly),
            Err(e) => return Err(e),
        };
        if set.attention >= Attention::Quiet || set.participation_mode != ParticipationMode::Active
        {
            return Ok(SourceIntakeState::RecordOnly);
        }
        if set.item_intake == ItemIntakeMode::Direct
            && let Some(authorized_by) = set
                .item_intake_set_by
                .filter(|actor| !actor.trim().is_empty())
        {
            return Ok(SourceIntakeState::Direct { authorized_by });
        }
        Ok(SourceIntakeState::Propose)
    }

    fn proposal_options(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<Vec<SourceDecisionOption>> {
        let SourceRef::ChannelSpace { space_id, .. } = source else {
            return Ok(Vec::new());
        };
        let Some(space) = steve_store::channel_spaces::rows::get_in_workspace(w, ws, space_id)?
        else {
            return Ok(Vec::new());
        };
        if space.status != "active" || space.connection_id.is_empty() {
            return Ok(Vec::new());
        }
        let set = match spaces::settings(w, space_id) {
            Ok(set) => set,
            Err(ApiError::NotFound(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let is_dm = space.kind == SpaceKind::Dm.code();
        let mut options = Vec::new();
        if set.participation_mode == ParticipationMode::Active {
            let label = if is_dm {
                steve_i18n::t!("channels.intake.option.dm_record_only")
            } else {
                steve_i18n::t!("channels.intake.option.space_record_only")
            };
            options.push(SourceDecisionOption {
                id: OPTION_SPACE_RECORD_ONLY.into(),
                label,
                creates_item: false,
                supersedes_scope: true,
                requires_owner: true,
            });
        }
        if set.item_intake != ItemIntakeMode::Direct
            && steve_store::connections::lifecycle::has_enabled_cap(
                w,
                &space.connection_id,
                spaces::RECEIVE_CAP,
            )?
        {
            let label = if is_dm {
                steve_i18n::t!("channels.intake.option.dm_direct_items")
            } else {
                steve_i18n::t!("channels.intake.option.space_direct_items")
            };
            options.push(SourceDecisionOption {
                id: OPTION_SPACE_DIRECT_ITEMS.into(),
                label,
                creates_item: true,
                supersedes_scope: false,
                requires_owner: true,
            });
        }
        Ok(options)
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
        let SourceRef::ChannelSpace { space_id, .. } = source else {
            return Err(ApiError::invalid("source"));
        };
        let viewer = Viewer::bare(ws, actor);
        match option_id {
            OPTION_SPACE_RECORD_ONLY => {
                spaces::patch(
                    w,
                    &viewer,
                    space_id,
                    &spaces::SpacePatch {
                        participation_mode: Some(ParticipationMode::Record.code().into()),
                        ..Default::default()
                    },
                    now,
                )?;
                Ok(SourceOptionResult {
                    changed: true,
                    supersede_scope: Some(source.scope_key()),
                })
            }
            OPTION_SPACE_DIRECT_ITEMS => {
                spaces::patch(
                    w,
                    &viewer,
                    space_id,
                    &spaces::SpacePatch {
                        item_intake: Some(ItemIntakeMode::Direct.code().into()),
                        ..Default::default()
                    },
                    now,
                )?;
                Ok(SourceOptionResult {
                    changed: true,
                    supersede_scope: None,
                })
            }
            _ => Err(ApiError::invalid("choice")),
        }
    }

    fn on_item_materialized(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
        links: &[PendingLinkSpec],
        item_id: &str,
    ) -> ApiResult<()> {
        let SourceRef::ChannelSpace { space_id, .. } = source else {
            return Ok(());
        };
        for spec in links {
            if spec.predicate == "from" && spec.object_kind == "chan_message" {
                steve_store::channel_message_repo::ingress::link_item(w, &spec.object_id, item_id)?;
                steve_store::channel_message_repo::emit(w, ws, space_id, &spec.object_id);
            }
        }
        Ok(())
    }
}
