//! The skills of the library a Bot uses, on their way to its sessions' harnesses
//! (`steve_modules::caps::skills`).
//!
//! When a session is opened or reopened on a Node ([`super::node_runtime`]), the skills its Bot has
//! switched on go into [`OpenSession::skills`] as they are then. The Node writes them where the
//! session's harness adapter declares it reads skills, in the session's own harness directory;
//! an adapter that declares none gets none. The same path serves every harness and every Node.
//!
//! [`OpenSession::skills`]: steve_node_api::OpenSession::skills

use steve_node_api::Skill;
use steve_store::change_requests::ChangeRequests;
use steve_store::{Read, caps::skills::Skills, session_repo::session_item_context};

/// The skills `session`'s harness is given: the ones its Bot has switched on, as they are now,
/// plus the resolved `pr-review` skill when executing a change-request review item.
pub fn for_session(r: &mut impl Read, session: &str) -> steve_store::Result<Vec<Skill>> {
    let mut skills: Vec<Skill> = Skills(r)
        .enabled_for_session(session)?
        .into_iter()
        .map(|s| Skill {
            name: s.name,
            description: s.description,
            content: s.content,
        })
        .collect();
    if let Some(ctx) = session_item_context(r, session)?
        && ChangeRequests(r).is_review_item(&ctx.workspace_id, &ctx.item_id)?
    {
        let resolved = steve_flow::change_request::resolve_review_skill(
            r,
            &ctx.workspace_id,
            ctx.project_id.as_deref(),
        )?;
        // Project override / resolved skill takes precedence over any generic same-name skill.
        skills.retain(|s| {
            s.name != resolved.name
                && s.name != steve_flow::change_request::DEFAULT_REVIEW_SKILL_NAME
        });
        skills.push(Skill {
            name: steve_flow::change_request::DEFAULT_REVIEW_SKILL_NAME.into(),
            description: resolved.description,
            content: resolved.content,
        });
    }
    Ok(skills)
}
