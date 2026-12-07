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

test("parseSemver and compareSemver follow SemVer 2.0.0 precedence without regexes", () => {
  assert.deepEqual(m.parseSemver("1.2.3"), { major: 1, minor: 2, patch: 3, prerelease: [] })
  assert.equal(m.parseSemver("01.2.3"), null)
  assert.equal(m.parseSemver("1.2"), null)
  assert.equal(m.parseSemver("1.2.3-"), null)
  assert.equal(m.parseSemver("1.2.3-01"), null)
  assert.equal(m.parseSemver("1.2.3+"), null)

  assert.equal(m.compareSemver("0.2.0", "0.1.0"), 1)
  assert.equal(m.compareSemver("0.1.0", "0.2.0"), -1)
  assert.equal(m.compareSemver("0.10.0", "0.2.0"), 1)
  assert.equal(m.compareSemver("1.0.0-alpha.1", "1.0.0-alpha.beta"), -1)
  assert.equal(m.compareSemver("1.0.0-rc.1", "1.0.0"), -1)
  assert.equal(m.compareSemver("1.0.0+build.1", "1.0.0+build.2"), 0)
  assert.equal(m.compareSemver("invalid", "1.0.0"), null)
})

test("versionHistory, latestChangelog, canSwitchVersion, and previousVersionAction enforce direction and compatibility", () => {
  const p = makePlugin({
    id: "bridge",
    version: "0.3.0",
    latest: "0.4.0",
    update: true,
    installed: { version: "0.2.0", previous_version: "0.1.0", installed: 1, config: [] },
    versions: [
      { version: "0.4.0", protocol: 2, compatible: false, available: true, changelog: { en: "Future", "zh-CN": "未来版本" } },
      { version: "0.3.0", protocol: 1, compatible: true, available: true, changelog: { en: "Fix reconnect", "zh-CN": "修复断线重连" } },
      { version: "0.2.0", protocol: 1, compatible: true, available: true, changelog: "Initial" },
      { version: "0.1.0", protocol: 1, compatible: false, available: false, changelog: "Legacy" },
    ],
  })

  // S1-2: latestChangelog follows latest compatible p.version, not incompatible p.latest
  assert.equal(m.latestChangelog(p, "zh-CN"), "修复断线重连")
  assert.equal(m.latestChangelog(p, "fr"), "Fix reconnect")

  // Owner: newer incompatible -> null, newer compatible -> upgrade, current -> null, older cached -> rollback
  assert.equal(m.canSwitchVersion(p, p.versions[0], true), null)
  assert.equal(m.canSwitchVersion(p, p.versions[1], true), "upgrade")
  assert.equal(m.canSwitchVersion(p, p.versions[2], true), null)
  assert.equal(m.canSwitchVersion(p, p.versions[3], true), "rollback")
  assert.deepEqual(m.previousVersionAction(p), { version: "0.1.0", direction: "rollback" })
  // Member never gets switch actions
  assert.equal(m.canSwitchVersion(p, p.versions[1], false), null)

  // Post-rollback: previous_version is newer than current installed version
  const afterRollback = makePlugin({
    id: "bridge",
    version: "0.3.0",
    installed: { version: "0.1.0", previous_version: "0.2.0", installed: 1, config: [] },
    versions: [
      { version: "0.2.0", protocol: 1, compatible: true, available: true },
      { version: "0.1.0", protocol: 1, compatible: true, available: true },
    ],
  })
  assert.equal(m.canSwitchVersion(afterRollback, afterRollback.versions[0], true), "upgrade")
  assert.deepEqual(m.previousVersionAction(afterRollback), { version: "0.2.0", direction: "restore" })

  // Cached newer version that is no longer available in store index uses parameterless restore_cached
  const cachedUnlisted = makePlugin({
    id: "bridge",
    version: "0.1.0",
    installed: { version: "0.1.0", previous_version: "0.2.0", installed: 1, config: [] },
    versions: [
      { version: "0.2.0", protocol: 1, compatible: false, available: false },
      { version: "0.1.0", protocol: 1, compatible: true, available: true },
    ],
  })
  assert.equal(m.canSwitchVersion(cachedUnlisted, cachedUnlisted.versions[0], true), "restore_cached")
  assert.deepEqual(m.previousVersionAction(cachedUnlisted), { version: "0.2.0", direction: "restore" })

  // Uninstalled fallback version history when versions array is absent does not fabricate a protocol number
  const legacy = makePlugin({ id: "plain", version: "1.0.0", versions: undefined })
  assert.equal(m.versionHistory(legacy).length, 1)
  assert.equal(m.versionHistory(legacy)[0].protocol, null)
  assert.equal(m.canSwitchVersion(legacy, m.versionHistory(legacy)[0], true), "install")
})

test("summarizeUninstallImpact lists connections blocker, cache, Vault secrets, and shared-only companion data purge", () => {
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

  const perInstance = makePlugin({
    id: "cal",
    installed: {
      version: "1.0.0",
      installed: 1,
      config: [],
      has_companion: true,
      companion: { id: "cal-worker", scope: "per_instance", configured: true, config: [] },
    },
  })
  const perInstImpact = m.summarizeUninstallImpact(perInstance)
  assert.ok(perInstImpact)
  assert.equal(perInstImpact.hasCompanion, true)
  assert.equal(perInstImpact.removesVaultSecrets, false)
  assert.equal(perInstImpact.canPurgeCompanionData, false)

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
    href: "#/settings/connections/any-platform",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "provider", platform: "acme/chat 1" })), {
    kind: "integrations",
    href: "#/settings/connections/acme%2Fchat%201",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "provider", platform: null })), {
    kind: "integrations",
    href: "#/settings/connections",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "provider", platform: "   " })), {
    kind: "integrations",
    href: "#/settings/connections",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "theme" })), {
    kind: "appearance",
    href: "#/settings/look",
  })
  assert.deepEqual(m.pluginDestination(makePlugin({ kind: "driver" })), {
    kind: "data",
    href: "#/settings/retention",
  })
  assert.equal(m.pluginDestination(makePlugin({ kind: "unknown" })), null)
})

test("isHttpUrl and connectionDetailHref validate URLs and build connection detail routes", () => {
  assert.equal(m.isHttpUrl("https://example.org/docs"), true)
  assert.equal(m.isHttpUrl("http://127.0.0.1:8080/status"), true)
  assert.equal(m.isHttpUrl("javascript:alert(1)"), false)
  assert.equal(m.isHttpUrl("/relative/path"), false)
  assert.equal(m.isHttpUrl(null), false)

  assert.equal(m.connectionDetailHref("con_abc123"), "#/settings/connections/connections/con_abc123")
  assert.equal(m.connectionDetailHref("con/with space"), "#/settings/connections/connections/con%2Fwith%20space")
  assert.equal(m.connectionDetailHref(null), "#/settings/connections")
  assert.equal(m.connectionDetailHref(""), "#/settings/connections")
})

test("provider plugin discovery, shared companion gating, and optional blank config serialization", () => {
  const unconfiguredShared = makePlugin({
    id: "chat-gw-plugin",
    name: { en: "Chat Gateway", "zh-CN": "聊天网关" },
    kind: "provider",
    platform: "acme-im",
    platform_name: { en: "Acme IM", "zh-CN": "Acme 聊天" },
    identities: ["self", "bot"],
    installed: {
      version: "0.4.0",
      installed: 1,
      has_companion: true,
      config: [
        { key: "gateway_url", label: "Gateway URL", required: false, secret: false },
        { key: "gateway_token", label: "Gateway Token", required: false, secret: true },
      ],
      companion: { id: "chat-gw", scope: "shared", configured: false, config: [] },
    },
  })
  const readyProvider = makePlugin({
    id: "cal-plugin",
    name: "Calendar Bridge",
    kind: "provider",
    platform: "acme-cal",
    identities: ["self"],
    installed: {
      version: "1.0.0",
      installed: 1,
      has_companion: true,
      config: [{ key: "api_key", label: "API key", required: true, secret: true }],
      companion: {
        id: "cal-sidecar",
        scope: "per_instance",
        configured: true,
        config: [{ key: "poll_url", label: "Poll URL", required: true, secret: false }],
      },
    },
  })
  const themePlugin = makePlugin({
    id: "ocean",
    kind: "theme",
    installed: { version: "1.0.0", installed: 1, config: [] },
  })
  const uninstalledProvider = makePlugin({
    id: "uninstalled-im",
    kind: "provider",
    platform: "acme-im",
    installed: null,
  })

  const view = {
    target: "aarch64-apple-darwin",
    owner: true,
    stores: [
      makeStore({ id: "private", official: false, private: true, plugins: [unconfiguredShared, themePlugin] }),
      makeStore({ id: "official", official: true, plugins: [readyProvider, uninstalledProvider] }),
    ],
  }

  assert.deepEqual(
    m.installedProviderPlugins(view).map((e) => e.plugin.id),
    ["cal-plugin", "chat-gw-plugin"],
  )
  assert.deepEqual(
    m.providerPluginsForPlatform(view, "acme-im").map((e) => e.plugin.id),
    ["chat-gw-plugin"],
  )
  assert.equal(m.findPluginEntry(view, "private", "chat-gw-plugin")?.plugin.id, "chat-gw-plugin")
  assert.equal(m.findPluginEntry(view, "private", "missing"), null)

  assert.equal(m.isSharedCompanionUnconfigured(unconfiguredShared), true)
  assert.equal(m.isSharedCompanionUnconfigured(readyProvider), false)
  assert.equal(m.defaultPluginIdentity(unconfiguredShared), "self")
  assert.equal(m.defaultPluginIdentity(makePlugin({ identities: undefined })), undefined)

  // Optional fields (e.g. gateway_url / gateway_token provided by bundled shared companion) may remain blank
  const optionalFields = m.pluginConnectFields(unconfiguredShared)
  assert.equal(m.arePluginFieldsSatisfied(optionalFields, {}), true)
  assert.equal(m.arePluginFieldsSatisfied(optionalFields, { gateway_url: "   ", gateway_token: "" }), true)
  assert.deepEqual(m.serializePluginConfig(optionalFields, { gateway_url: "   ", gateway_token: "" }), {})
  assert.deepEqual(
    m.serializePluginConfig(optionalFields, { gateway_url: " http://127.0.0.1:9000 ", gateway_token: "" }),
    { gateway_url: "http://127.0.0.1:9000" },
  )

  // Required fields and per-instance companion fields still gate submission
  const reqFields = m.pluginConnectFields(readyProvider)
  const compFields = m.perInstanceCompanionFields(readyProvider)
  assert.equal(m.arePluginFieldsSatisfied(reqFields, {}), false)
  assert.equal(m.arePluginFieldsSatisfied(reqFields, { api_key: "k1" }), true)
  assert.equal(compFields.length, 1)
  assert.equal(m.arePluginFieldsSatisfied(compFields, {}), false)
  assert.equal(m.arePluginFieldsSatisfied(compFields, { poll_url: "https://cal.example/feed" }), true)
  assert.equal(m.perInstanceCompanionFields(unconfiguredShared).length, 0)

  // Attention filtering on Integrations overview surfaces plugins needing shared companion setup
  const installed = m.installedProviderPlugins(view)
  assert.deepEqual(
    m.filterInstalledProviderPlugins(installed, { query: "", onlyAttention: true, locale: "zh-CN" }).map((e) => e.plugin.id),
    ["chat-gw-plugin"],
  )
  assert.deepEqual(
    m.filterInstalledProviderPlugins(installed, { query: "聊天网关", onlyAttention: false, locale: "zh-CN" }).map((e) => e.plugin.id),
    ["chat-gw-plugin"],
  )
})

test("pluginsReferenceAnyConnection matches only installed provider plugin connection ids", () => {
  const installedProvider = makePlugin({
    id: "bridge-im",
    kind: "provider",
    installed: { version: "1.0.0", installed: 1, config: [] },
    connections: [
      { instance: "inst-1", connection: "con_1", status: { state: "running" } },
      { instance: "inst-2", connection: null, status: { state: "waiting" } },
    ],
  })
  const uninstalledProvider = makePlugin({
    id: "old-im",
    kind: "provider",
    installed: null,
    connections: [{ instance: "inst-3", connection: "con_uninstalled", status: { state: "stopped" } }],
  })
  const theme = makePlugin({
    id: "ocean",
    kind: "theme",
    installed: { version: "1.0.0", installed: 1, config: [] },
    connections: [{ instance: "inst-4", connection: "con_theme", status: { state: "running" } }],
  })
  const view = {
    target: "aarch64-apple-darwin",
    owner: true,
    stores: [makeStore({ id: "s1", plugins: [installedProvider, uninstalledProvider, theme] })],
  }

  assert.equal(m.pluginsReferenceAnyConnection(view, new Set(["con_1"])), true)
  assert.equal(m.pluginsReferenceAnyConnection(view, new Set(["other", "con_1"])), true)
  assert.equal(m.pluginsReferenceAnyConnection(view, new Set(["other"])), false)
  assert.equal(m.pluginsReferenceAnyConnection(view, new Set(["con_uninstalled"])), false)
  assert.equal(m.pluginsReferenceAnyConnection(view, new Set(["con_theme"])), false)
  assert.equal(m.pluginsReferenceAnyConnection(view, new Set()), false)
  assert.equal(m.pluginsReferenceAnyConnection(null, new Set(["con_1"])), false)
})

test("collectAttentionItems and countTabIndicators surface discarded stale store cache", () => {
  const staleStore = makeStore({
    id: "stale-lib",
    name: null,
    checked: null,
    plugins: [],
    error: "the index: missing field `latest`",
    error_code: "stale_index_cache",
    needs_refresh: true,
  })
  const view = {
    target: "aarch64-apple-darwin",
    owner: true,
    stores: [staleStore],
  }
  const attention = m.collectAttentionItems(view)
  assert.deepEqual(
    attention.failedStores.map((s) => s.id),
    ["stale-lib"],
  )
  const counts = m.countTabIndicators(view)
  assert.equal(counts.sourcesTroubles, 1)
})

test("unsupportedReasonSpec distinguishes retired protocols from newer Hub requirements", () => {
  assert.deepEqual(m.unsupportedReasonSpec("protocol_retired", { protocol: 1 }), {
    key: "pages:plugins.protocolRetiredVersion",
    params: { version: 1 },
    tone: "neutral",
  })
  assert.deepEqual(m.unsupportedReasonSpec("protocol_retired"), {
    key: "pages:plugins.protocolRetired",
    tone: "neutral",
  })
  assert.deepEqual(m.unsupportedReasonSpec("protocol_newer", { protocol: 99 }), {
    key: "pages:plugins.needsNewer",
    tone: "warning",
  })
  assert.deepEqual(m.unsupportedReasonSpec("min_hub", { minHub: "0.99.0" }), {
    key: "pages:plugins.needsNewerHub",
    params: { version: "0.99.0" },
    tone: "warning",
  })
  assert.deepEqual(m.unsupportedReasonSpec("kind"), {
    key: "pages:plugins.unsupportedKind",
    tone: "neutral",
  })
  assert.deepEqual(m.unsupportedReasonSpec(null), {
    key: "pages:plugins.incompatible",
    tone: "neutral",
  })
})

test("pluginLeftovers sorts installs before instances, builds typed removal targets, and rolls into attention indicators", () => {
  const leftovers = [
    { kind: "instance", key: "inst_b", id: "inst_b", reason: "unreadable", removable: true },
    { kind: "install", key: "z-lib/old-im", store: "z-lib", plugin: "old-im", reason: "invalid_manifest", removable: true },
    { kind: "instance", key: "inst_a", id: "inst_a", reason: "missing_manifest", removable: true },
    { kind: "install", key: "a-lib/bad.pkg", store: "a-lib", plugin: "bad.pkg", reason: "invalid_id", removable: true },
  ]
  const view = { target: "aarch64-apple-darwin", owner: true, stores: [], leftovers }
  const sorted = m.pluginLeftovers(view)
  assert.deepEqual(
    sorted.map((item) => `${item.kind}:${item.key}`),
    ["install:a-lib/bad.pkg", "install:z-lib/old-im", "instance:inst_a", "instance:inst_b"],
  )
  assert.deepEqual(m.pluginLeftoverTarget(sorted[0]), { kind: "install", store: "a-lib", plugin: "bad.pkg" })
  assert.deepEqual(m.pluginLeftoverTarget(sorted[2]), { kind: "instance", id: "inst_a" })
  assert.equal(
    m.pluginLeftoverTarget({ kind: "install", key: "broken", reason: "invalid_manifest", removable: true }),
    null,
  )
  assert.equal(m.leftoverReasonKey("missing_manifest"), "pages:plugins.leftoverReason.missingManifest")
  assert.equal(m.leftoverReasonKey("unreadable"), "pages:plugins.leftoverReason.unreadable")
  assert.equal(
    m.leftoverReasonKey("temporarily_unreadable"),
    "pages:plugins.leftoverReason.temporarilyUnreadable",
  )
  assert.equal(m.leftoverReasonKey("invalid_manifest"), "pages:plugins.leftoverReason.invalidManifest")
  assert.equal(m.leftoverReasonKey("invalid_id"), "pages:plugins.leftoverReason.invalidId")

  assert.equal(m.canRemoveLeftover(sorted[0], true), true)
  assert.equal(m.canRemoveLeftover(sorted[0], false), false)
  assert.equal(
    m.canRemoveLeftover(
      { kind: "instance", key: "inst_temp", id: "inst_temp", reason: "temporarily_unreadable", removable: false },
      true,
    ),
    false,
  )
  assert.equal(
    m.canRemoveLeftover(
      { kind: "instance", key: "inst_temp_default", id: "inst_temp_default", reason: "temporarily_unreadable" },
      true,
    ),
    false,
  )
  assert.equal(
    m.canRemoveLeftover(
      { kind: "instance", key: "inst_missing_flag", id: "inst_missing_flag", reason: "invalid_manifest" },
      true,
    ),
    false,
  )
  assert.equal(
    m.canRemoveLeftover(
      { kind: "instance", key: "inst_active", id: "inst_active", reason: "unreadable", removable: false },
      true,
    ),
    false,
  )
  assert.equal(
    m.canRemoveLeftover({ kind: "install", key: "broken", reason: "invalid_manifest", removable: true }, true),
    false,
  )

  const attn = m.collectAttentionItems(view)
  assert.equal(attn.leftovers.length, 4)
  const counts = m.countTabIndicators(view)
  assert.equal(counts.installedCount, 0)
  assert.equal(counts.leftoversCount, 4)
  assert.equal(counts.installedTroubles, 4)
})
