use super::*;

install! { prepare(reg, _cx) [mut registry] => [registry] {
    registry.item_source(Box::new(steve_digest::attention::DigestAttentionProvider));
    registry.decision(
        steve_types::GOAL_PROPOSAL_SUBJECT_TYPE,
        Box::new(steve_digest::goals::GoalProposalDecisions),
    );
    registry.decision(
        steve_types::ATTENTION_TYPE_REVIEW_SUBJECT_TYPE,
        Box::new(steve_modules::attention::AttentionTypeReviewDecisions),
    );
}}

install! { routes(reg, _cx) [mut module_routes] => [module_routes] {
    module_routes = module_routes.merge(steve_digest::routes());
}}

install! { start(reg, _cx) [mut jobs, modules] => [jobs, modules] {
    // Deterministic intake; the ordinary digest schedule consumes these packets through tools.
    {
        let modules = modules.clone();
        jobs.push(Job::task("digest.intake", move || steve_digest::job::task(modules)));
    }
}}
