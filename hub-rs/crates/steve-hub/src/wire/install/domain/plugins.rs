use super::*;

install! { prepare(reg, _cx) [mut registry] => [plugin_install_slot, registry] {
    let plugin_install_slot = crate::plugins::mcp::register(&mut registry);
}}

install! { install(reg, cx) [plugin_install_slot, vault] => [plugins, vault] {
    let Env { steve_home, vars, store, .. } = cx.clone();
    // plugins: the libraries, what is installed from them, one process per connected plugin
    let plugins = crate::plugins::Plugins::new(
        steve_home,
        vars(crate::plugins::LIBRARY_VAR),
        store.clone(),
        vault.clone(),
    )
    .map_err(|e| BackendError::msg(format!("plugins: {e}")))?;
    plugin_install_slot.bind(plugins.clone());
    if vars(crate::plugins::AUTO_SYNC_VAR).as_deref().map(str::trim) == Some("off") {
        plugins.set_auto_sync(false);
    }
    plugins.set_owned_procs_dir(cx.data_dir.join(steve_runtime::process::OWNED_PROCS_SUBDIR));
    {
        let p = plugins.clone();
        crate::metrics::set_plugin_pids(move || p.running_pids());
    }
}}

install! { routes(reg, _cx) [conns, mut module_routes, plugins] => [conns, module_routes, plugins] {
    module_routes = module_routes.merge(crate::plugins::api::routes(plugins.clone(), conns.clone()));
}}

install! { jobs(reg, cx) [mut jobs, modules, plugins] => [jobs, modules, plugins] {
    let Env { bus, core, store, .. } = cx.clone();
    let initial = std::sync::Arc::new(std::sync::Mutex::new(Some(bus.tap(|event| {
        matches!(
            event.as_domain(),
            Some(steve_types::DomainEvent::Channels(
                steve_types::ChannelsEvent::Connection { .. }
            ))
        )
    }))));
    let bus_sup = bus.clone();
    let plugins_job = plugins.clone();
    let modules_job = modules.clone();
    jobs.push(Job::supervised("plugins.supervise", move || {
        let events = initial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| {
                bus_sup.tap(|event| {
                    matches!(
                        event.as_domain(),
                        Some(steve_types::DomainEvent::Channels(
                            steve_types::ChannelsEvent::Connection { .. }
                        ))
                    )
                })
            });
        plugins_job.clone().supervise(modules_job.clone(), events)
    }));

    // Durable post-commit runner for owner-settled `plugin_install` decisions: recovers any
    // interrupted rows on startup, drains pending rows from `plugin_install_effects`, and wakes
    // on every commit to that table (never relies on lossy in-memory bus events).
    let plugins_dec = plugins.clone();
    let store_dec = store.clone();
    let core_dec = core.clone();
    jobs.push(Job::supervised("plugins.decisions", move || {
        let wake = store_dec.commit_wake(&["plugin_install_effects"]);
        let plugins = plugins_dec.clone();
        let store = store_dec.clone();
        let core = core_dec.clone();
        async move {
            let mut recovered =
                crate::plugins::mcp::try_recover_interrupted_decisions(&store).await;
            crate::plugins::mcp::drain_pending_decisions(&plugins, &store, &core).await;
            let mut poll =
                tokio::time::interval(crate::plugins::mcp::PLUGIN_INSTALL_FALLBACK_POLL);
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Consume the immediate first tick so fallback polling runs one full interval after startup.
            poll.tick().await;
            loop {
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = poll.tick() => {}
                }
                if !recovered {
                    recovered =
                        crate::plugins::mcp::try_recover_interrupted_decisions(&store).await;
                }
                crate::plugins::mcp::drain_pending_decisions(&plugins, &store, &core).await;
            }
        }
    }));
}}
