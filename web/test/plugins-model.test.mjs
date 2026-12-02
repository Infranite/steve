import assert from "node:assert/strict"
import { test } from "node:test"

const m = await import("../src/plugins-model.ts")

const makePlugin = (overrides = {}) => ({
  id: "sample",
  name: { en: "Sample", "zh-CN": "示例" },
  summary: { en: "Sample summary", "zh-CN": "示例简介" },
  kind: "provider",
  version: "0.2.0",
  latest: "0.2.0",
  homepage: null,
  config: [],
  listed: true,
  unsupported: null,
  available: true,
  installed: null,
  update: false,
  connections: [],
  ...overrides,
})

const makeStore = (overrides = {}) => ({
  id: "custom",
  name: { en: "Custom", "zh-CN": "自定义库" },
  checked: 1_796_140_800_000,
  official: false,
  private: false,
  plugins: [],
  ...overrides,
})

test("orderedStores places official stores first while preserving relative order", () => {
  const stores = [
    makeStore({ id: "team-a", official: false }),
    makeStore({ id: "official", official: true }),
    makeStore({ id: "team-b", official: false }),
  ]
  assert.deepEqual(
    m.orderedStores(stores).map((s) => s.id),
    ["official", "team-a", "team-b"],
  )
})

test("groupInstalledByKind orders provider, driver, theme, other and drops empty groups", () => {
  const store = makeStore({
    plugins: [
      makePlugin({ id: "t1", kind: "theme", installed: { version: "1.0.0", installed: 1, config: [] } }),
      makePlugin({ id: "u1", kind: "provider", installed: null }),
      makePlugin({ id: "p1", kind: "provider", installed: { version: "0.1.0", installed: 1, config: [] } }),
      makePlugin({ id: "x1", kind: "custom_kind", installed: { version: "0.1.0", installed: 1, config: [] } }),
    ],
  })
  const entries = m.flattenStorePlugins({ target: "aarch64-apple-darwin", owner: true, stores: [store] })
  const groups = m.groupInstalledByKind(entries)
  assert.deepEqual(
    groups.map((g) => [g.kind, g.entries.map((e) => e.plugin.id)]),
    [
      ["provider", ["p1"]],
      ["theme", ["t1"]],
      ["other", ["x1"]],
    ],
  )
})

test("filterStoreEntries excludes unlisted plugins and matches query across name, platform, and capabilities", () => {
  const s1 = makeStore({
    id: "official",
    official: true,
    plugins: [
      makePlugin({
        id: "chat-bridge",
        name: { en: "Chat Bridge", "zh-CN": "消息桥接" },
        platform: "acme-chat",
        platform_name: { en: "Acme Chat", "zh-CN": "Acme 聊天" },
        capabilities: [{ id: "im.read", risk: "read", label: { en: "Read threads", "zh-CN": "读取群聊" } }],
      }),
      makePlugin({ id: "s3-backup", kind: "driver", name: "S3 Storage", summary: "Object backup driver" }),
      makePlugin({ id: "retired", listed: false, installed: { version: "0.1.0", installed: 1, config: [] } }),
    ],
  })
  const s2 = makeStore({
    id: "private-corp",
    private: true,
    plugins: [makePlugin({ id: "nord", kind: "theme", name: "Nord Theme" })],
  })
  const all = m.flattenStorePlugins({ target: "aarch64-apple-darwin", owner: true, stores: [s2, s1] })

  assert.deepEqual(
    m.filterStoreEntries(all, { query: "", kind: "all", storeId: null, locale: "zh-CN" }).map((e) => e.plugin.id),
    ["chat-bridge", "s3-backup", "nord"],
  )
  assert.deepEqual(
    m.filterStoreEntries(all, { query: "读取群聊", kind: "provider", storeId: null, locale: "zh-CN" }).map((e) => e.plugin.id),
    ["chat-bridge"],
  )
  assert.deepEqual(
    m.filterStoreEntries(all, { query: "", kind: "all", storeId: "private-corp", locale: "en" }).map((e) => e.plugin.id),
    ["nord"],
  )
})

test("companion health, runtime polling, and attention items roll up accurately", () => {
  const sharedUnconfigured = makePlugin({
    id: "shared-unconf",
    installed: {
      version: "0.1.0",
      installed: 1,
      config: [],
      has_companion: true,
      companion: { id: "gw", scope: "shared", configured: false, config: [{ key: "secret", label: "Secret", secret: true, required: true }] },
    },
  })
  assert.equal(m.pluginHealth(sharedUnconfigured), "needs_config")
  assert.equal(m.summarizeCompanion(sharedUnconfigured)?.state, "unconfigured")

  const sharedWaiting = makePlugin({
    id: "shared-wait",
    installed: {
      version: "0.2.0",
      installed: 1,
      config: [],
      has_companion: true,
      companion: {
        id: "gw",
        scope: "shared",
        configured: true,
        config: [],
        status: { state: "waiting", error: "health probe 503" },
      },
    },
  })
  assert.equal(m.pluginHealth(sharedWaiting), "waiting")

  const perInstanceCompDown = makePlugin({
    id: "per-inst",
    installed: {
      version: "0.1.0",
      installed: 1,
      config: [],
      has_companion: true,
      companion: { id: "sidecar", scope: "per_instance", configured: true, config: [] },
    },
    connections: [
      {
        instance: "i1",
        connection: "c1",
        status: { state: "running" },
        companion_status: { state: "stopped", error: "exit 1" },
      },
    ],
  })
  assert.equal(m.pluginHealth(perInstanceCompDown), "stopped")

  const view = {
    target: "aarch64-apple-darwin",
    owner: true,
    stores: [
      makeStore({
        id: "s1",
        error: "502 bad gateway",
        plugins: [sharedUnconfigured, sharedWaiting, perInstanceCompDown],
      }),
    ],
  }
  assert.equal(m.hasUnsettledRuntime(view), true)
  const attn = m.collectAttentionItems(view)
  assert.equal(attn.downConnections.length, 0)
  assert.deepEqual(
    attn.downCompanions.map((x) => x.plugin.id),
    ["shared-wait", "per-inst"],
  )
  assert.equal(attn.failedStores.length, 1)

  const indicators = m.countTabIndicators(view)
  assert.equal(indicators.installedCount, 3)
  assert.equal(indicators.installedTroubles, 2)
  assert.equal(indicators.sourcesTroubles, 1)
})

test("versionHistory, latestChangelog, and canSwitchVersion enforce compatibility and cached rollback", () => {
  const p = makePlugin({
    id: "bridge",
    version: "0.3.0",
    latest: "0.3.0",
    update: true,
    installed: { version: "0.2.0", previous_version: "0.1.0", installed: 1, config: [] },
    versions: [
      { version: "0.3.0", protocol: 1, compatible: true, available: true, changelog: { en: "Fix reconnect", "zh-CN": "修复断线重连" } },
      { version: "0.2.0", protocol: 1, compatible: true, available: true, changelog: "Initial" },
      { version: "0.1.0", protocol: 1, compatible: false, available: false, changelog: "Legacy" },
      { version: "0.4.0", protocol: 2, compatible: false, available: true, changelog: "Future" },
    ],
  })

  assert.equal(m.latestChangelog(p, "zh-CN"), "修复断线重连")
  assert.equal(m.latestChangelog(p, "fr"), "Fix reconnect")

  // Owner: current -> null, newer compatible -> rollback/switch, cached previous -> rollback even when marked incompatible, uncached incompatible -> null
  assert.equal(m.canSwitchVersion(p, p.versions[0], true), "rollback")
  assert.equal(m.canSwitchVersion(p, p.versions[1], true), null)
  assert.equal(m.canSwitchVersion(p, p.versions[2], true), "rollback")
  assert.equal(m.canSwitchVersion(p, p.versions[3], true), null)
  // Member never gets switch actions
  assert.equal(m.canSwitchVersion(p, p.versions[0], false), null)

  // Uninstalled fallback version history when versions array is absent
  const legacy = makePlugin({ id: "plain", version: "1.0.0", versions: undefined })
  assert.equal(m.versionHistory(legacy).length, 1)
  assert.equal(m.canSwitchVersion(legacy, m.versionHistory(legacy)[0], true), "install")
})

test("summarizeUninstallImpact lists connections blocker, cache, Vault secrets, and companion data purge", () => {
  const connected = makePlugin({
    id: "bridge",
    installed: {
      version: "0.2.0",
      previous_version: "0.1.0",
      installed: 1,
      config: [],
      has_companion: true,
      companion: { id: "bridge-gw", scope: "shared", configured: true, config: [] },
    },
    connections: [{ instance: "i1", connection: "c1", status: { state: "running" } }],
  })
  const impact = m.summarizeUninstallImpact(connected)
  assert.ok(impact)
  assert.equal(impact.blockedByConnections, true)
  assert.equal(impact.previousVersion, "0.1.0")
  assert.equal(impact.removesVaultSecrets, true)
  assert.equal(impact.canPurgeCompanionData, true)

  const theme = makePlugin({
    id: "ocean",
    kind: "theme",
    installed: { version: "1.0.0", installed: 1, config: [] },
  })
  const themeImpact = m.summarizeUninstallImpact(theme)
  assert.ok(themeImpact)
  assert.equal(themeImpact.isTheme, true)
  assert.equal(themeImpact.blockedByConnections, false)
  assert.equal(themeImpact.canPurgeCompanionData, false)
})

test("pluginDestination routes strictly by platform-agnostic kind", () => {
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "provider", platform: "any-platform" })), {
    kind: "integrations",
    href: "#/integrations",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "theme" })), {
    kind: "appearance",
    href: "#/settings/look",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "driver" })), {
    kind: "data",
    href: "#/settings/data",
  })
  assert.equal(m.pluginDestination(makePlugin({ kind: "unknown" })), null)
})

test("domainsOfPlugin, facets, and groupInstalledByDomain classify multi-capability plugins cleanly", () => {
  const multi = makePlugin({
    id: "workspace-suite",
    name: { en: "Workspace Suite", "zh-CN": "协同套件" },
    capabilities: [
      { id: "im.receive", risk: "read" },
      { id: "calendar.read", risk: "read" },
      { id: "docs.read", risk: "read" },
    ],
    installed: { version: "0.2.0", installed: 1, config: [], private_data_bytes: 254_000 },
    connections: [
      {
        instance: "i1",
        connection: "con_1",
        account_name: "林舟",
        status: { state: "running" },
        linked: [
          { domain: "im", count: 12, href: "#/channels/acc/con_1" },
          { domain: "calendar", count: 19, active: 6, href: "#/calendar" },
        ],
      },
    ],
  })
  const drv = makePlugin({
    id: "s3-driver",
    kind: "driver",
    installed: { version: "1.0.0", installed: 1, config: [] },
  })
  const thm = makePlugin({
    id: "ocean",
    kind: "theme",
    installed: { version: "1.0.0", installed: 1, config: [] },
  })
  const store = makeStore({ id: "official", official: true, plugins: [multi, drv, thm] })
  const entries = m.flattenStorePlugins({ target: "aarch64-apple-darwin", owner: true, stores: [store] })

  assert.deepEqual(m.domainsOfPlugin(multi), ["im", "calendar", "docs"])
  assert.deepEqual(m.availableFilterFacets(entries), [
    { id: "im", count: 1 },
    { id: "calendar", count: 1 },
    { id: "docs", count: 1 },
    { id: "driver", count: 1 },
    { id: "theme", count: 1 },
  ])
  assert.deepEqual(
    m.groupInstalledByDomain(entries).map((g) => [g.key, g.entries.map((e) => e.plugin.id)]),
    [
      ["im", ["workspace-suite"]],
      ["calendar", ["workspace-suite"]],
      ["docs", ["workspace-suite"]],
      ["driver", ["s3-driver"]],
      ["theme", ["ocean"]],
    ],
  )
  assert.deepEqual(
    m.filterInstalledEntries(entries, { query: "林舟", facet: "calendar", locale: "zh-CN" }).map((e) => e.plugin.id),
    ["workspace-suite"],
  )
  assert.deepEqual(
    m.filterStoreEntries(entries, { query: "", kind: "all", domain: "docs", storeId: null, locale: "zh-CN" }).map((e) => e.plugin.id),
    ["workspace-suite"],
  )
  assert.deepEqual(m.pluginLinkedTotals(multi), [
    { domain: "im", count: 12, active: undefined, errors: undefined, href: "#/channels/acc/con_1" },
    { domain: "calendar", count: 19, active: 6, errors: undefined, href: "#/calendar" },
  ])
})

test("abnormal-only health and process state helpers keep healthy states quiet", () => {
  assert.equal(m.isAbnormalHealth("running"), false)
  assert.equal(m.isAbnormalHealth("idle"), false)
  assert.equal(m.isAbnormalHealth("theme"), false)
  assert.equal(m.isAbnormalHealth("theme", true), true)
  assert.equal(m.isAbnormalHealth("waiting"), true)
  assert.equal(m.isAbnormalHealth("stopped"), true)
  assert.equal(m.isAbnormalHealth("needs_config"), true)
  assert.equal(m.isAbnormalHealth("starting"), true)
  assert.equal(m.isAbnormalProcessState("running"), false)
  assert.equal(m.isAbnormalProcessState("waiting"), true)
  assert.equal(m.connectionDetailHref("con_29eaf", "acc_1"), "#/integrations/connections/con_29eaf")
  assert.equal(m.connectionDetailHref(null, "acc_1"), "#/accounts/acc_1")
  assert.equal(m.formatBytesCompact(512), "512 B")
  assert.equal(m.formatBytesCompact(254_000), "248 KB")
  assert.equal(m.formatBytesCompact(2_621_440), "2.5 MB")
})
