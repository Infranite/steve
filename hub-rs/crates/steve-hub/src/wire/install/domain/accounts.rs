use super::*;

/// Single assembly point for contacts [`Ports`], shared across routes, decision handlers,
/// connections, channels, extensions, and MCP tools so no merge path omits a hook.
pub(crate) fn assemble_contacts_ports() -> steve_modules::contacts::Ports {
    let mut ports = steve_modules::accounts::ports();
    ports
        .hooks
        .push(Arc::new(steve_knowledge::party_memory::MemoryFileHooks));
    ports
}

install! { prepare(reg, _cx) [] => [ports, registry] {
    let mut registry = Registry::new();
    let ports = assemble_contacts_ports();
    steve_modules::accounts::register(&mut registry);
}}

install! { routes(reg, _cx) [conns, mut module_routes] => [conns, module_routes] {
    module_routes = module_routes.merge(steve_modules::accounts::routes(conns.clone()));
}}
