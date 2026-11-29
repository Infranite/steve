use super::*;

install! { install(reg, cx) [core, db, mut jobs] => [core, db, jobs, price_url] {
    let HubEnv { cfg, vars, .. } = *cx;
    // statistics: the item facts refresher runs after boot (after recover has closed the turns the
    // restart cut); the routes sit with the module routes behind the login (jobs already holds the
    // module and Node jobs)
    {
        let db = db.clone();
        jobs.push(Job::task("stats.refresh", move || {
            steve_stats::Refresher::new().task(db)
        }));
    }
    let price_url = crate::price_sync::url(vars("STEVE_PRICE_CATALOG_URL").as_deref());
    {
        let db = db.clone();
        let price_url = price_url.clone();
        jobs.push(Job::task("prices.sync", move || {
            crate::price_sync::task(db, price_url)
        }));
    }
    if !cfg.diagnostic() {
        let worker = crate::wire::delegated_approval::DelegatedApprovalWorker::new(
            db.clone(),
            core.clone(),
        );
        jobs.push(Job::task("delegated_approval.worker", move || worker.task()));
    }
}}

install! { routes(reg, cx) [mut built, db, harnesses, host, price_url, routed] => [built, db, harnesses, host, module_routes, routed] {
    let HubEnv { bus, cfg, .. } = *cx;
    let module_routes = std::mem::take(&mut built.routes)
        .merge(crate::api::stats::routes(
            crate::api::stats::StatsApi::new(db.clone(), bus.clone(), price_url)
                .with_harness_source(harnesses.source()),
        ))
        .merge(crate::api::approval::routes(
            db.clone(),
            routed.clone(),
            host.approval.clone(),
            harnesses.clone(),
            cfg.diagnostic(),
        ));
}}
