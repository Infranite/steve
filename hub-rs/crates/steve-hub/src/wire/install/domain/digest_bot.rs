use super::*;

install! { routes(reg, cx) [flow, mut module_routes] => [flow, module_routes] {
    module_routes = module_routes.merge(crate::wire::digest_bot::routes(
        flow.clone(),
        Some(cx.core.clone()),
    ));
}}

install! { jobs(reg, _cx) [flow, mut jobs, modules] => [flow, jobs, modules] {
    let m = modules.clone();
    let f = flow.clone();
    jobs.push(Job::supervised("digest.bot", move || {
        crate::wire::digest_bot::run(m.clone(), f.clone())
    }));
}}
