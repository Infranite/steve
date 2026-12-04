import assert from "node:assert/strict"
import { test } from "node:test"
import {
  areaAvailableCodes,
  buildConnectionsModel,
  buildProviderIdentityLayout,
  connectionAttention,
  connectionSubline,
  displayableHandle,
  domainsOfConnection,
  filterAccountConnections,
  filterDomainSections,
  isActiveBotConnection,
  providersMissingBot,
  shouldShowBrowseControls,
  toggleSingleCap,
} from "../src/integrations/connections-model.ts"
import {
  MAX_TRIGGER_WORDS,
  prepareTriggerWordAdd,
  triggerScopeKind,
  triggerWhoKind,
} from "../src/channels/trigger-model.ts"

const okHealth = { last_ok: 1000, last_error: "", error_at: 0 }

function sampleIntegrations() {
  const openlarkChat = {
    id: "con_29eaf",
    account_id: "acc_1",
    adapter: "ext_ws",
    adapter_name: "其他聊天工具",
    provider: "feishu",
    provider_name: "飞书 / Lark",
    plugin_id: "openlark",
    identity: "self",
    name: "林舟",
    handle: "lark-1:id:u_1",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: 1000,
    caps: ["msg.receive"],
    available_caps: ["msg.receive", "msg.send_as_user"],
    capabilities: [
      { area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] },
      { area: "send_as_you", state: "off", missing_scopes: [], suggested_scopes: [], caps: [] },
    ],
    owner: { party_id: "p_me", name: "林舟", is_me: true },
    linked: [{ domain: "im", count: 12, href: "#/channels/acc/con_29eaf" }],
  }
  const openlarkCal = {
    id: "con_43a8",
    account_id: "acc_2",
    adapter: "ext_ws",
    adapter_name: "其他聊天工具",
    provider: "feishu",
    provider_name: "飞书 / Lark",
    plugin_id: "openlark-connector",
    identity: "self",
    name: "林舟",
    handle: "lark-cal:id:u_1",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: 1000,
    caps: ["msg.receive"],
    available_caps: ["msg.receive", "msg.send_as_user"],
    capabilities: [
      { area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] },
    ],
    owner: { party_id: "p_me", name: "林舟", is_me: true },
    linked: [{ domain: "calendar", count: 19, active: 6, href: "#/calendar" }],
  }
  const ghConn = {
    id: "con_gh",
    account_id: "acc_gh",
    adapter: "github_app",
    adapter_name: "GitHub App",
    provider: "github",
    provider_name: "GitHub",
    identity: "app",
    name: "steve-infranite[bot]",
    handle: "steve-infranite[bot]",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: 1000,
    caps: ["repo.read"],
    available_caps: ["repo.read", "repo.write"],
    capabilities: [
      { area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read"] },
    ],
    linked: [{ domain: "repo", count: 4, active: 4, href: "#/github" }],
  }
  return {
    areas: [],
    domains: [
      { id: "im", label: "消息（IM）", areas: ["channel", "send_as_you"] },
      { id: "calendar", label: "日历", areas: ["calendar"] },
      { id: "docs", label: "文档与知识", areas: ["docs", "sheets"] },
      { id: "directory", label: "通讯录与组织架构", areas: ["directory"] },
      { id: "mail", label: "邮件", areas: ["mail"] },
      { id: "repo", label: "代码托管", areas: ["repo"] },
      { id: "tasks", label: "任务、会议与审批", areas: ["tasks", "approval", "minutes"] },
    ],
    callback_urls: [],
    installations: [],
    providers: [
      {
        id: "feishu",
        name: "飞书 / Lark",
        status: "supported",
        adapters: [],
        areas: [{ area: "channel", state: "supported" }, { area: "directory", state: "supported" }],
        connections: [openlarkChat, openlarkCal],
      },
      {
        id: "github",
        name: "GitHub",
        status: "supported",
        adapters: [],
        areas: [{ area: "repo", state: "supported" }],
        connections: [ghConn],
      },
      {
        id: "mail",
        name: "邮箱",
        status: "supported",
        adapters: [],
        areas: [{ area: "mail", state: "supported" }],
        connections: [],
      },
      {
        id: "ics",
        name: "ICS 日历",
        status: "supported",
        adapters: [],
        areas: [{ area: "calendar", state: "supported" }],
        connections: [],
      },
      {
        id: "ext_ws",
        name: "其他聊天工具",
        status: "supported",
        adapters: [],
        areas: [{ area: "channel", state: "supported" }],
        connections: [],
      },
    ],
  }
}

test("projects split Feishu openlark and openlark-connector into separate IM and Calendar domains", () => {
  const model = buildConnectionsModel(sampleIntegrations())
  assert.deepEqual(model.active.map((s) => s.id), ["im", "calendar", "repo"])
  assert.deepEqual(model.active[0].entries.map((e) => e.resolved.connection.id), ["con_29eaf"])
  assert.deepEqual(model.active[1].entries.map((e) => e.resolved.connection.id), ["con_43a8"])
  assert.deepEqual(model.active[2].entries.map((e) => e.resolved.connection.id), ["con_gh"])

  // Generic ext_ws is hidden from connectable providers when concrete providers exist for IM.
  assert.deepEqual(model.active[0].connectableProviders.map((p) => p.id), ["feishu"])

  // Unconnected domains only list domains with concrete connectable providers (directory, mail).
  assert.deepEqual(model.unconnected.map((s) => s.id), ["directory", "mail"])
  assert.equal(model.attention.length, 0)
  assert.equal(shouldShowBrowseControls(model), true)
})

test("healthy connections emit no attention badge; abnormal ones emit typed attention", () => {
  const ig = sampleIntegrations()
  const [chat, cal] = ig.providers[0].connections
  assert.equal(connectionAttention(chat), null)
  assert.equal(connectionAttention(chat, "im"), null)
  assert.equal(connectionAttention(cal, "calendar"), null)

  assert.deepEqual(connectionAttention({ ...chat, status: "paused" }), { kind: "paused" })
  assert.deepEqual(connectionAttention({ ...chat, status: "reauth" }), { kind: "reauth" })
  assert.deepEqual(connectionAttention({ ...chat, installed: false }), { kind: "not_installed" })
  assert.deepEqual(
    connectionAttention({ ...cal, linked: [{ domain: "calendar", count: 19, active: 6, errors: 2, href: "#/calendar" }] }, "calendar"),
    { kind: "sync_error", count: 2 },
  )
  assert.deepEqual(
    connectionAttention({
      ...chat,
      capabilities: [{ area: "channel", state: "missing", missing_scopes: ["im:chat:readonly"], suggested_scopes: [], caps: [] }],
    }, "im"),
    { kind: "missing", count: 1 },
  )
})

test("multi-domain connection projects across all active domains while deduplicating By Account", () => {
  const ig = sampleIntegrations()
  const unified = {
    ...ig.providers[0].connections[0],
    id: "con_unified",
    capabilities: [
      { area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] },
      { area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] },
      { area: "docs", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["docs.read"] },
    ],
    linked: [
      { domain: "im", count: 12, href: "#/channels/acc/con_unified" },
      { domain: "calendar", count: 19, active: 6, href: "#/calendar" },
    ],
  }
  ig.providers[0].connections = [unified]
  ig.providers[1].connections = []
  const model = buildConnectionsModel(ig)
  assert.deepEqual(model.active.map((s) => s.id), ["im", "calendar", "docs"])
  assert.equal(model.all.length, 1)
  assert.deepEqual(model.all[0].domains, ["im", "calendar", "docs"])
})

test("filters domain sections and account list by query, domain chip, and attention", () => {
  const ig = sampleIntegrations()
  ig.providers[0].connections[1].linked = [{ domain: "calendar", count: 19, active: 6, errors: 1, href: "#/calendar" }]
  const model = buildConnectionsModel(ig)

  const onlyAttn = filterDomainSections(model, { query: "", domain: "all", onlyAttention: true })
  assert.deepEqual(onlyAttn.active.map((s) => s.id), ["calendar"])
  assert.equal(onlyAttn.unconnected.length, 0)

  const byPlugin = filterAccountConnections(model, { query: "openlark-connector", domain: "all", onlyAttention: false })
  assert.deepEqual(byPlugin.map((r) => r.connection.id), ["con_43a8"])
})

test("displayableHandle hides duplicate names and opaque ext_ws handles", () => {
  const ig = sampleIntegrations()
  assert.equal(displayableHandle(ig.providers[0].connections[0]), null)
  assert.equal(displayableHandle(ig.providers[1].connections[0]), null)
  assert.equal(displayableHandle({ ...ig.providers[1].connections[0], handle: "alice@example.com" }), "alice@example.com")
})

test("prepareTriggerWordAdd normalizes leading slash and enforces Hub limits", () => {
  assert.deepEqual(prepareTriggerWordAdd("  steve ", ["/ai", "/bot"]), { ok: true, word: "/steve" })
  assert.deepEqual(prepareTriggerWordAdd("/ops_1", []), { ok: true, word: "/ops_1" })
  assert.deepEqual(prepareTriggerWordAdd("   ", ["/bot"]), { ok: false, reason: "empty" })
  assert.deepEqual(prepareTriggerWordAdd("/bot", ["/ai", "/bot"]), { ok: false, reason: "duplicate" })
  assert.deepEqual(prepareTriggerWordAdd("bad word!", []), { ok: false, reason: "invalid" })
  assert.deepEqual(prepareTriggerWordAdd("/" + "a".repeat(21), []), { ok: false, reason: "invalid" })
  const full = Array.from({ length: MAX_TRIGGER_WORDS }, (_, i) => `/w${i}`)
  assert.deepEqual(prepareTriggerWordAdd("/extra", full), { ok: false, reason: "limit" })
})

test("triggerScopeKind and triggerWhoKind classify Hub trigger arrays deterministically", () => {
  assert.equal(triggerScopeKind([], "*", "dm:*"), "all")
  assert.equal(triggerScopeKind(["*"], "*", "dm:*"), "all")
  assert.equal(triggerScopeKind(["dm:*"], "*", "dm:*"), "dms")
  assert.equal(triggerScopeKind(["spc_1"], "*", "dm:*"), "some")
  assert.equal(triggerWhoKind(undefined), "me")
  assert.equal(triggerWhoKind(["me"]), "me")
  assert.equal(triggerWhoKind(["*"]), "anyone")
  assert.equal(triggerWhoKind(["p_1", "p_2"]), "some")
})

test("atomic capability toggles never silently grant write caps when re-enabling read-only connections", () => {
  const repoCap = { area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read"] }
  const available = ["repo.read", "repo.write"]
  assert.deepEqual(areaAvailableCodes(repoCap, available), ["repo.read", "repo.write"])

  // Disabling repo.read then re-enabling repo.read preserves read-only and never adds repo.write.
  const afterOff = toggleSingleCap(["repo.read"], available, "repo.read", false)
  assert.deepEqual(afterOff, [])
  const afterOn = toggleSingleCap(afterOff, available, "repo.read", true)
  assert.deepEqual(afterOn, ["repo.read"])
  assert.equal(afterOn.includes("repo.write"), false)

  // Un-available capability codes are rejected, and stale unavailable codes are pruned.
  assert.deepEqual(toggleSingleCap(["cal.read"], ["cal.read"], "cal.write", true), ["cal.read"])
  assert.deepEqual(
    toggleSingleCap(["msg.receive", "msg.send_as_user"], ["msg.receive", "cal.read"], "cal.read", true),
    ["msg.receive", "cal.read"],
  )
})

test("Feishu bot missing only directory scopes badges directory without badging healthy IM", () => {
  const ig = sampleIntegrations()
  const bot = {
    ...ig.providers[0].connections[0],
    id: "con_bot_dir",
    adapter: "feishu_app",
    identity: "bot",
    caps: ["msg.receive", "msg.send"],
    available_caps: ["msg.receive", "msg.send", "directory.read"],
    capabilities: [
      { area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive", "msg.send"] },
      { area: "directory", state: "missing", missing_scopes: ["contact:department.base:readonly"], suggested_scopes: [], caps: [] },
    ],
    detail: {
      app_id: "cli_1",
      domain: "feishu",
      console_url: "https://open.feishu.cn/app/cli_1",
      permissions_url: "https://open.feishu.cn/app/cli_1/auth",
      publish_url: "https://open.feishu.cn/app/cli_1/version",
      missing: [
        { scope: "contact:department.base:readonly", purpose: "组织架构同步", level: "directory", status: "missing" },
      ],
    },
    linked: [{ domain: "im", count: 8, href: "#/channels/acc/con_bot_dir" }],
  }
  assert.equal(connectionAttention(bot, "im"), null)
  assert.deepEqual(connectionAttention(bot, "directory"), { kind: "missing", count: 1 })
  assert.deepEqual(connectionAttention(bot), { kind: "missing", count: 1 })
})

test("connections with an off capability still project into that domain so users can re-enable it", () => {
  const ig = sampleIntegrations()
  const hybrid = {
    ...ig.providers[0].connections[0],
    id: "con_hybrid_off",
    capabilities: [
      { area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] },
      { area: "calendar", state: "off", missing_scopes: [], suggested_scopes: [], caps: [] },
    ],
    linked: [{ domain: "im", count: 4, href: "#/channels/acc/con_hybrid_off" }],
  }
  assert.deepEqual(domainsOfConnection(hybrid, ig.providers[0]), ["im", "calendar"])
})

test("connectionSubline and search isolate connection tenant_name from unrelated owner party names", () => {
  const ig = sampleIntegrations()
  const model = buildConnectionsModel({
    ...ig,
    providers: [
      ...ig.providers,
      {
        id: "github",
        name: "GitHub",
        status: "supported",
        adapters: [],
        areas: [{ area: "repo", state: "supported" }],
        connections: [
          {
            id: "con_gh_1",
            account_id: "acc_gh_1",
            adapter: "github_app",
            adapter_name: "GitHub App",
            identity: "bot",
            name: "steve-one[bot]",
            handle: "steve-one[bot]",
            status: "ok",
            health: okHealth,
            last_sync: null,
            capabilities: [{ area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read"] }],
            owner: { party_id: "p_unrelated", name: "Unrelated Feishu Org", is_me: false },
            tenant_name: "acme-labs",
            installed: true,
          },
          {
            id: "con_gh_2",
            account_id: "acc_gh_2",
            adapter: "github_app",
            adapter_name: "GitHub App",
            identity: "bot",
            name: "acme-labs",
            handle: "acme-labs",
            status: "ok",
            health: okHealth,
            last_sync: null,
            capabilities: [{ area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read"] }],
            tenant_name: "acme-labs",
            installed: true,
          },
        ],
      },
    ],
  })
  const gh1 = model.all.find((r) => r.connection.id === "con_gh_1")
  const gh2 = model.all.find((r) => r.connection.id === "con_gh_2")
  assert.ok(gh1 && gh2)
  assert.equal(connectionSubline(gh1), "GitHub · acme-labs")
  assert.equal(connectionSubline(gh2), "GitHub")
  assert.equal(
    filterDomainSections(model, { query: "Unrelated Feishu Org", domain: "all", onlyAttention: false }).active.length,
    0,
  )
  assert.deepEqual(
    filterDomainSections(model, { query: "acme-labs", domain: "repo", onlyAttention: false }).active[0]?.entries.map(
      (e) => e.resolved.connection.id,
    ),
    ["con_gh_1", "con_gh_2"],
  )
})

test("providersMissingBot and buildProviderIdentityLayout split bot and self strictly from structured fields", () => {
  const selfConn = {
    id: "con_self_plugin",
    account_id: "acc_self",
    adapter: "ext_ws",
    adapter_name: "External",
    provider: "chat-acme",
    provider_name: "Chat Acme",
    plugin_id: "acme-plugin",
    identity: "self",
    name: "User",
    handle: "acme-1:id:u_1",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: 1000,
    capabilities: [{ area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] }],
  }
  const activeBot = {
    ...selfConn,
    id: "con_bot_active",
    adapter: "acme_bot",
    adapter_name: "Bot",
    identity: "bot",
    name: "Duty Bot",
  }
  const revokedBot = { ...activeBot, id: "con_bot_revoked", status: "revoked" }
  const uninstalledBot = { ...activeBot, id: "con_bot_uninstalled", installed: false }

  assert.equal(isActiveBotConnection(activeBot), true)
  assert.equal(isActiveBotConnection(revokedBot), false)
  assert.equal(isActiveBotConnection(uninstalledBot), false)
  assert.equal(isActiveBotConnection(selfConn), false)

  const chatProviderNoBot = {
    id: "chat-acme",
    name: "Chat Acme",
    status: "supported",
    adapters: [
      { id: "acme_bot", name: "Bot", identity: "bot", auth: "credential", device: false, capabilities: [], pairing: null, channel: null },
      { id: "acme_self", name: "Self", identity: "self", auth: "oauth", device: true, capabilities: [], pairing: null, channel: null },
    ],
    areas: [{ area: "channel", state: "supported" }],
    connections: [selfConn, revokedBot, uninstalledBot],
  }
  const genericExtWs = {
    id: "ext_ws",
    name: "Generic",
    status: "supported",
    adapters: [{ id: "ext_ws.bot", name: "Bot", identity: "bot", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
    areas: [{ area: "channel", state: "supported" }],
    connections: [],
  }
  const codeProvider = {
    id: "code-host",
    name: "Code Host",
    status: "supported",
    adapters: [{ id: "code_app", name: "App", identity: "app", auth: "managed", device: false, capabilities: [], pairing: null, channel: null }],
    areas: [{ area: "repo", state: "supported" }],
    connections: [],
  }

  assert.deepEqual(providersMissingBot([chatProviderNoBot, genericExtWs, codeProvider], "im").map((p) => p.id), ["chat-acme"])
  assert.deepEqual(providersMissingBot([chatProviderNoBot, genericExtWs, codeProvider], "calendar"), [])

  const chatProviderWithBot = { ...chatProviderNoBot, connections: [selfConn, activeBot] }
  assert.deepEqual(providersMissingBot([chatProviderWithBot], "im"), [])

  const selfPlugin = { id: "acme-plugin", identities: ["self"] }
  const botOnlyPlugin = { id: "acme-bot-plugin", identities: ["bot"] }
  const dualPlugin = { id: "acme-dual-plugin", identities: ["self", "bot"] }
  const selfInst = { id: "inst_self", provider: "chat-acme", provider_name: "Chat Acme", name: "User", status: "ok", missing: 0, identities: [{ kind: "you", connection: selfConn }] }
  const botInst = { id: "inst_bot", provider: "chat-acme", provider_name: "Chat Acme", name: "Duty Bot", status: "ok", missing: 0, identities: [{ kind: "steve", connection: activeBot }] }

  const layoutNoBot = buildProviderIdentityLayout(
    chatProviderNoBot,
    [selfInst],
    [selfPlugin, botOnlyPlugin],
    (p) => p.identities,
  )
  assert.equal(layoutNoBot.split, true)
  assert.equal(layoutNoBot.hasBuiltInBotAdapter, true)
  assert.equal(layoutNoBot.hasActiveBot, false)
  assert.equal(layoutNoBot.expandBuiltInBotGuide, true)
  assert.deepEqual(layoutNoBot.botInstallations, [])
  assert.deepEqual(layoutNoBot.selfInstallations.map((i) => i.id), ["inst_self"])
  assert.deepEqual(layoutNoBot.botPlugins.map((p) => p.id), ["acme-bot-plugin"])
  assert.deepEqual(layoutNoBot.selfPlugins.map((p) => p.id), ["acme-plugin"])

  const layoutWithBot = buildProviderIdentityLayout(
    chatProviderWithBot,
    [botInst, selfInst],
    [selfPlugin, dualPlugin],
    (p) => p.identities,
  )
  assert.equal(layoutWithBot.split, true)
  assert.equal(layoutWithBot.hasActiveBot, true)
  assert.equal(layoutWithBot.expandBuiltInBotGuide, false)
  assert.deepEqual(layoutWithBot.botInstallations.map((i) => i.id), ["inst_bot"])
  assert.deepEqual(layoutWithBot.selfInstallations.map((i) => i.id), ["inst_self"])
  assert.deepEqual(layoutWithBot.selfPlugins.map((p) => p.id), ["acme-plugin", "acme-dual-plugin"])

  const layoutNoBotAdapter = buildProviderIdentityLayout(codeProvider, [], [selfPlugin], (p) => p.identities)
  assert.equal(layoutNoBotAdapter.split, false)
})
