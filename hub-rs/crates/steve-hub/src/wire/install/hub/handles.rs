use super::*;

install! { install(reg, cx) [auth, backend, built, core, harnesses, jobs, local_runtime, mcp, module_routes, node_ops, nodes, routed, workspaces] => [] {
    let history = local_runtime
        .as_ref()
        .map(|r| r.node() as Arc<dyn steve_node_api::Discovery>);
    let tasks = Arc::new(crate::jobs::Tasks::default());
    let hw_cfg = crate::health_watch::HealthWatchConfig::from_vars(|k| (cx.vars)(k), cx.cfg.disk)
        .map_err(|e| BackendError::msg(e.to_string()))?;
    let hub_version = option_env!("STEVE_BUILD_VERSION")
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_owned();
    let backup_path = cx.cfg.backup.then(|| cx.cfg.home.join("backups"));
    let inspector = Arc::new(crate::health_watch::SystemHostInspector::new(
        cx.cfg.home.clone(),
        cx.cfg.data_dir.clone(),
        backup_path,
        cx.cfg.diagnostic(),
    ));
    let health_watch = Some(Arc::new(crate::health_watch::HealthWatch::new(
        crate::health_watch::HealthWatchDeps {
            store: built.modules.store.clone(),
            cfg: hw_cfg,
            home: cx.cfg.home.clone(),
            data_dir: cx.cfg.data_dir.clone(),
            hub_version,
            nodes: nodes.clone(),
            plugins: Some(built.plugins.clone()),
            lifecycle: built.lifecycle.clone(),
            channels: Some(built.seams.channels.clone()),
            vault: Some(built.plugins.vault()),
            inspector,
            clock: built.modules.clock.clone(),
        },
    )));
    reg.wired = Some(Wired {
        history,
        backend,
        #[cfg(test)]
        core: core.clone(),
        domain: Arc::new(crate::wire::core::CoreDomain {
            core,
            jobs: tasks,
            plugins: built.plugins.clone(),
            routed,
            harnesses: harnesses.clone(),
            nodes: nodes.clone(),
            lifecycle: built.lifecycle.clone(),
            channels: Some(built.seams.channels.clone()),
            thread_recover_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }),
        auth: auth.router(),
        oidc: Some(Arc::new(auth.clone())),
        mcp: Some(mcp),
        modules: Some(built.modules),
        module_routes,
        root_routes: built.root_routes,
        ports: built.ports,
        seams: built.seams,
        tools: built.tools,
        jobs,
        nodes,
        node_ops: Some(node_ops),
        node: local_runtime,
        workspaces,
        harnesses,
        lifecycle: built.lifecycle,
        health_watch,
        #[cfg(test)]
        tool_service: reg.tool_service.take().expect("MCP tools installed"),
    });
}}
