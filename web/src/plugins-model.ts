/* Pure view-model helpers for 设置 · 插件 (web/src/plugins.tsx): deterministic grouping,
 * search/filter, runtime/companion health rollup, version rollback eligibility, uninstall impact
 * summary, and platform-agnostic destination routing. Kept DOM-free so unit tests verify every
 * contract directly under Node. */
import type {
  Plugin,
  PluginCapabilityRisk,
  PluginCompanionScope,
  PluginConfigField,
  PluginInstance,
  PluginState,
  PluginStore,
  PluginText,
  PluginVersionSummary,
  PluginsView,
} from "./api/plugins.ts"

export type PluginTab = "installed" | "store" | "sources"
export type PluginKindFilter = "all" | "provider" | "driver" | "theme"
export type PluginKindGroupKey = "provider" | "driver" | "theme" | "other"
export type PluginEntry = { store: PluginStore; plugin: Plugin }

export type PluginHealthKind =
  | "running"
  | "starting"
  | "waiting"
  | "stopped"
  | "needs_config"
  | "theme"
  | "idle"

export type CompanionSummary = {
  id: string
  scope: PluginCompanionScope
  configured: boolean
  state: PluginState | "unconfigured" | "per_instance"
  pid?: number
  error?: string
  endpoint?: string
  needsAttention: boolean
}

export type UninstallImpact = {
  pluginId: string
  installedVersion: string
  previousVersion: string | null
  isTheme: boolean
  activeConnections: PluginInstance[]
  blockedByConnections: boolean
  hasCompanion: boolean
  companionId: string | null
  companionScope: PluginCompanionScope | null
  removesVaultSecrets: boolean
  canPurgeCompanionData: boolean
}

export type PluginDestination =
  | { kind: "integrations"; href: "#/integrations" }
  | { kind: "appearance"; href: "#/settings/look" }
  | { kind: "data"; href: "#/settings/data" }
  | null

export type AttentionItems = {
  downConnections: { store: PluginStore; plugin: Plugin; connection: PluginInstance }[]
  downCompanions: { store: PluginStore; plugin: Plugin; companion: CompanionSummary }[]
  failedStores: PluginStore[]
}

export type TabIndicators = {
  installedCount: number
  storeCount: number
  sourcesCount: number
  updateCount: number
  installedTroubles: number
  sourcesTroubles: number
}

export type PluginVersionDisplay = Omit<PluginVersionSummary, "protocol"> & {
  protocol: number | null
}

const KIND_ORDER: readonly PluginKindGroupKey[] = ["provider", "driver", "theme", "other"]

/** Polling cadence (ms) while a plugin instance or companion daemon is starting or backing off. */
export const PLUGIN_UNSETTLED_POLL_MS = 5000

/** Maximum capability pills rendered directly on a store catalog card before collapsing into `+N`. */
export const STORE_CARD_CAPABILITY_LIMIT = 2

/** Maximum theme validation errors shown inline on a refused theme card. */
export const THEME_REFUSED_ERROR_LIMIT = 3

/** Stable composite identifier for a plugin scoped to its source store. */
export const pluginEntryKey = (storeId: string, pluginId: string): string => `${storeId}/${pluginId}`

/** Validate whether a plugin homepage string is an explicit http(s) URL without regex heuristics. */
export function isHttpUrl(raw: string | null | undefined): raw is string {
  if (!raw) return false
  try {
    const parsed = new URL(raw)
    return parsed.protocol === "http:" || parsed.protocol === "https:"
  } catch {
    return false
  }
}

/** Route an active plugin connection directly to its single-connection detail page in Integrations. */
export function connectionDetailHref(connectionId: string | null | undefined): string {
  return connectionId ? `#/integrations/connections/${encodeURIComponent(connectionId)}` : "#/integrations"
}

/** Look up a plugin entry by its composite store + plugin identifier. */
export function findPluginEntry(
  view: PluginsView | null | undefined,
  storeId: string,
  pluginId: string,
): PluginEntry | null {
  if (!view) return null
  const store = view.stores.find((s) => s.id === storeId)
  if (!store) return null
  const plugin = store.plugins.find((p) => p.id === pluginId)
  return plugin ? { store, plugin } : null
}

/** All installed Hub-managed provider plugins, official libraries first. */
export function installedProviderPlugins(view: PluginsView | null | undefined): PluginEntry[] {
  if (!view) return []
  return flattenStorePlugins(view).filter(({ plugin }) => Boolean(plugin.installed) && plugin.kind === "provider")
}

/** Installed provider plugins targeting a specific platform id (e.g. from `#/integrations/:provider`). */
export function providerPluginsForPlatform(
  view: PluginsView | null | undefined,
  platformId: string,
): PluginEntry[] {
  if (!platformId) return []
  return installedProviderPlugins(view).filter(({ plugin }) => plugin.platform === platformId)
}

/** Whether any installed provider plugin owns one of the given connection ids. */
export function pluginsReferenceAnyConnection(
  view: PluginsView | null | undefined,
  connectionIds: ReadonlySet<string>,
): boolean {
  if (!view || connectionIds.size === 0) return false
  return installedProviderPlugins(view).some((entry) =>
    entry.plugin.connections.some((c) => c.connection !== null && connectionIds.has(c.connection)),
  )
}

/** Whether a plugin declares a shared companion daemon that must be enabled before connecting. */
export function isSharedCompanionUnconfigured(plugin: Plugin): boolean {
  const comp = plugin.installed?.companion
  return comp?.scope === "shared" && !comp.configured
}

/** Effective connect form fields for an installed plugin, falling back to catalog declaration. */
export function pluginConnectFields(plugin: Plugin): PluginConfigField[] {
  return plugin.installed?.config ?? plugin.config
}

/** Config fields required when starting a per-instance companion alongside a new connection. */
export function perInstanceCompanionFields(plugin: Plugin): PluginConfigField[] {
  const comp = plugin.installed?.companion
  return comp?.scope === "per_instance" ? comp.config : []
}

/** Check that every required field has a non-empty value while allowing optional fields to stay blank. */
export function arePluginFieldsSatisfied(
  fields: readonly PluginConfigField[],
  values: Record<string, string>,
): boolean {
  return fields.every((f) => f.required === false || (values[f.key] ?? "").trim().length > 0)
}

/** Build the config payload sent to the Hub, omitting blank optional fields. */
export function serializePluginConfig(
  fields: readonly PluginConfigField[],
  values: Record<string, string>,
): Record<string, string> {
  const out: Record<string, string> = {}
  for (const f of fields) {
    const trimmed = (values[f.key] ?? "").trim()
    if (trimmed.length > 0) out[f.key] = trimmed
  }
  return out
}

/** Initial identity selection for connecting a provider plugin. */
export function defaultPluginIdentity(plugin: Plugin): "self" | "bot" | undefined {
  return plugin.identities?.[0]
}

/** Filter installed provider plugins on the Integrations overview by search text and attention toggle. */
export function filterInstalledProviderPlugins(
  entries: PluginEntry[],
  opts: { query: string; onlyAttention: boolean; locale: string },
): PluginEntry[] {
  const q = opts.query.trim().toLowerCase()
  return entries.filter(({ plugin }) => {
    if (opts.onlyAttention) {
      const comp = summarizeCompanion(plugin)
      if (!isSharedCompanionUnconfigured(plugin) && !comp?.needsAttention) return false
    }
    if (!q) return true
    const haystack = [
      plugin.id,
      resolvePluginText(plugin.name, opts.locale),
      resolvePluginText(plugin.name, "en"),
      resolvePluginText(plugin.summary, opts.locale),
      resolvePluginText(plugin.summary, "en"),
      plugin.platform ?? "",
      resolvePluginText(plugin.platform_name, opts.locale),
      ...(plugin.capabilities ?? []).flatMap((c) => [c.id, resolvePluginText(c.label, opts.locale)]),
    ]
      .join(" ")
      .toLowerCase()
    return haystack.includes(q)
  })
}

/** Resolve localized plugin copy in the active language, falling back to English, then first entry. */
export function resolvePluginText(text: PluginText | null | undefined, locale: string): string {
  if (typeof text === "string") return text
  if (!text) return ""
  return text[locale] ?? text.en ?? Object.values(text)[0] ?? ""
}

/** Order stores with official libraries first while keeping existing relative order inside each tier. */
export function orderedStores(stores: PluginStore[]): PluginStore[] {
  return [...stores].sort((a, b) => Number(b.official) - Number(a.official))
}

/** Flatten all plugins across stores, official stores first. */
export function flattenStorePlugins(view: PluginsView): PluginEntry[] {
  return orderedStores(view.stores).flatMap((store) => store.plugins.map((plugin) => ({ store, plugin })))
}

/** Count how many plugins from a store are currently installed on this Hub. */
export function storeInstalledCount(store: PluginStore): number {
  return store.plugins.reduce((sum, p) => sum + (p.installed ? 1 : 0), 0)
}

/** Map raw plugin kind string into one of the deterministic Installed section groups. */
export function kindGroupOf(kind: string): PluginKindGroupKey {
  return kind === "provider" || kind === "driver" || kind === "theme" ? kind : "other"
}

/** Group installed plugins by kind in fixed display order, omitting empty groups. */
export function groupInstalledByKind(entries: PluginEntry[]): { kind: PluginKindGroupKey; entries: PluginEntry[] }[] {
  const buckets = new Map<PluginKindGroupKey, PluginEntry[]>()
  for (const kind of KIND_ORDER) buckets.set(kind, [])
  for (const entry of entries) {
    if (!entry.plugin.installed) continue
    buckets.get(kindGroupOf(entry.plugin.kind))!.push(entry)
  }
  return KIND_ORDER
    .map((kind) => ({ kind, entries: buckets.get(kind)! }))
    .filter((group) => group.entries.length > 0)
}

/** Filter listed store plugins by search text, kind chip, and optional source store id. */
export function filterStoreEntries(
  entries: PluginEntry[],
  opts: { query: string; kind: PluginKindFilter; storeId: string | null; locale: string },
): PluginEntry[] {
  const q = opts.query.trim().toLowerCase()
  return entries.filter(({ store, plugin }) => {
    if (!plugin.listed) return false
    if (opts.storeId && store.id !== opts.storeId) return false
    if (opts.kind !== "all" && plugin.kind !== opts.kind) return false
    if (!q) return true
    const haystack = [
      plugin.id,
      resolvePluginText(plugin.name, opts.locale),
      resolvePluginText(plugin.name, "en"),
      resolvePluginText(plugin.summary, opts.locale),
      resolvePluginText(plugin.summary, "en"),
      plugin.platform ?? "",
      resolvePluginText(plugin.platform_name, opts.locale),
      ...(plugin.capabilities ?? []).flatMap((c) => [c.id, resolvePluginText(c.label, opts.locale)]),
    ]
      .join(" ")
      .toLowerCase()
    return haystack.includes(q)
  })
}

/** Summarize an installed plugin's bundled companion daemon state, if any. */
export function summarizeCompanion(plugin: Plugin): CompanionSummary | null {
  const comp = plugin.installed?.companion
  if (!comp) return null
  if (comp.scope === "shared") {
    if (!comp.configured) {
      return {
        id: comp.id,
        scope: comp.scope,
        configured: false,
        state: "unconfigured",
        endpoint: comp.endpoint,
        needsAttention: true,
      }
    }
    const state: PluginState = comp.status?.state ?? "stopped"
    return {
      id: comp.id,
      scope: comp.scope,
      configured: true,
      state,
      pid: comp.status?.pid,
      error: comp.status?.error,
      endpoint: comp.endpoint,
      needsAttention: state === "waiting" || state === "stopped",
    }
  }

  // per_instance companions run alongside each connection.
  const statuses = plugin.connections
    .map((c) => c.companion_status)
    .filter((s): s is NonNullable<PluginInstance["companion_status"]> => Boolean(s))
  const worst =
    statuses.find((s) => s.state === "waiting") ??
    statuses.find((s) => s.state === "stopped") ??
    statuses.find((s) => s.state === "starting") ??
    statuses.find((s) => s.state === "running")
  if (!worst) {
    return {
      id: comp.id,
      scope: comp.scope,
      configured: comp.configured,
      state: "per_instance",
      needsAttention: false,
    }
  }
  return {
    id: comp.id,
    scope: comp.scope,
    configured: comp.configured,
    state: worst.state,
    pid: worst.pid,
    error: worst.error,
    needsAttention: worst.state === "waiting" || worst.state === "stopped",
  }
}

/** Compute an installed plugin's single calm health classification across instances and companion. */
export function pluginHealth(plugin: Plugin): PluginHealthKind {
  if (plugin.kind === "theme") return "theme"
  const comp = summarizeCompanion(plugin)
  const states: PluginState[] = []
  for (const conn of plugin.connections) {
    states.push(conn.status.state)
    if (conn.companion_status) states.push(conn.companion_status.state)
  }
  if (comp && comp.scope === "shared" && comp.configured && comp.state !== "unconfigured" && comp.state !== "per_instance") {
    states.push(comp.state)
  }
  if (states.includes("waiting")) return "waiting"
  if (states.includes("stopped")) return "stopped"
  if (comp && comp.scope === "shared" && !comp.configured) return "needs_config"
  if (states.includes("starting")) return "starting"
  if (states.includes("running")) return "running"
  return "idle"
}

/** Whether any connection or companion daemon is mid-transition (starting/backing off) and needs polling. */
export function hasUnsettledRuntime(view: PluginsView): boolean {
  return view.stores.some((store) =>
    store.plugins.some((plugin) => {
      if (
        plugin.connections.some(
          (c) =>
            c.status.state === "starting" ||
            c.status.state === "waiting" ||
            c.companion_status?.state === "starting" ||
            c.companion_status?.state === "waiting",
        )
      ) {
        return true
      }
      const compState = plugin.installed?.companion?.status?.state
      return compState === "starting" || compState === "waiting"
    }),
  )
}

/** Collect actionable attention banners shown at the top of the Plugins settings pane. */
export function collectAttentionItems(view: PluginsView): AttentionItems {
  const downConnections: AttentionItems["downConnections"] = []
  const downCompanions: AttentionItems["downCompanions"] = []
  const failedStores = orderedStores(view.stores).filter((s) => Boolean(s.error || s.failed))

  for (const { store, plugin } of flattenStorePlugins(view)) {
    if (!plugin.installed) continue
    for (const connection of plugin.connections) {
      if (connection.status.state === "waiting" || connection.status.state === "stopped") {
        downConnections.push({ store, plugin, connection })
      }
    }
    const comp = summarizeCompanion(plugin)
    const connAlreadyFlagged = plugin.connections.some(
      (c) => c.status.state === "waiting" || c.status.state === "stopped",
    )
    if (
      comp &&
      comp.needsAttention &&
      ((comp.scope === "shared" && comp.configured) || (comp.scope === "per_instance" && !connAlreadyFlagged))
    ) {
      downCompanions.push({ store, plugin, companion: comp })
    }
  }
  return { downConnections, downCompanions, failedStores }
}

/** Whether an installed plugin has an actionable compatible upgrade available. */
export function hasActionableUpdate(plugin: Plugin): boolean {
  return Boolean(plugin.installed && plugin.update && plugin.listed && !plugin.unsupported && plugin.available)
}

/** Whether the owner can trigger an upgrade right now. */
export function canUpgradePlugin(plugin: Plugin, owner: boolean): boolean {
  return owner && hasActionableUpdate(plugin)
}

/** Whether the owner can install an uninstalled plugin right now. */
export function canInstallPlugin(plugin: Plugin, owner: boolean): boolean {
  return owner && !plugin.installed && !plugin.unsupported && plugin.available
}

/** Counts & attention tallies rendered in the 3-tab SegmentedControl. */
export function countTabIndicators(view: PluginsView): TabIndicators {
  const all = flattenStorePlugins(view)
  const installed = all.filter((e) => Boolean(e.plugin.installed))
  const listed = all.filter((e) => e.plugin.listed)
  const attention = collectAttentionItems(view)
  const updateCount = installed.filter((e) => hasActionableUpdate(e.plugin)).length
  return {
    installedCount: installed.length,
    storeCount: listed.length,
    sourcesCount: view.stores.length,
    updateCount,
    installedTroubles: attention.downConnections.length + attention.downCompanions.length,
    sourcesTroubles: attention.failedStores.length,
  }
}

/** Extract the latest release changelog note for a plugin, if provided by the store index. */
export function latestChangelog(plugin: Plugin, locale: string): string {
  const versions = plugin.versions ?? []
  if (!versions.length) return ""
  const target = plugin.latest || plugin.version
  const match = versions.find((v) => v.version === target) ?? versions[0]
  return resolvePluginText(match?.changelog, locale)
}

/** Return the version list to display in the detail sheet, falling back cleanly for legacy/unlisted entries. */
export function versionHistory(plugin: Plugin): PluginVersionDisplay[] {
  if (plugin.versions && plugin.versions.length > 0) return plugin.versions
  const version = plugin.installed?.version ?? plugin.version
  if (!version) return []
  return [
    {
      version,
      protocol: null,
      compatible: !plugin.unsupported,
      available: plugin.available,
      has_companion: Boolean(plugin.installed?.has_companion || plugin.has_companion),
    },
  ]
}

/** Determine whether the owner can switch/install a specific version row in the detail sheet. */
export function canSwitchVersion(
  plugin: Plugin,
  target: Pick<PluginVersionSummary, "version" | "compatible" | "available">,
  owner: boolean,
): "install" | "rollback" | null {
  if (!owner) return null
  if (!plugin.installed) {
    return target.compatible && target.available ? "install" : null
  }
  if (target.version === plugin.installed.version) return null
  const isCachedPrevious = plugin.installed.previous_version === target.version
  if (isCachedPrevious || (target.compatible && target.available)) return "rollback"
  return null
}

/** Summarize everything an uninstall will stop, delete, or keep before the owner confirms. */
export function summarizeUninstallImpact(plugin: Plugin): UninstallImpact | null {
  const inst = plugin.installed
  if (!inst) return null
  const hasCompanion = Boolean(inst.companion || inst.has_companion)
  const companionScope = inst.companion?.scope ?? null
  return {
    pluginId: plugin.id,
    installedVersion: inst.version,
    previousVersion: inst.previous_version ?? null,
    isTheme: plugin.kind === "theme",
    activeConnections: plugin.connections,
    blockedByConnections: plugin.connections.length > 0,
    hasCompanion,
    companionId: inst.companion?.id ?? null,
    companionScope,
    removesVaultSecrets: companionScope === "shared",
    canPurgeCompanionData: hasCompanion,
  }
}

/** Platform-agnostic destination route for managing or using an installed plugin. */
export function pluginDestination(plugin: Plugin): PluginDestination {
  if (plugin.kind === "provider") return { kind: "integrations", href: "#/integrations" }
  if (plugin.kind === "theme") return { kind: "appearance", href: "#/settings/look" }
  if (plugin.kind === "driver") return { kind: "data", href: "#/settings/data" }
  return null
}

/** Calm semantic badge tone for declared plugin capability risk tiers. */
export function capabilityRiskTone(risk: PluginCapabilityRisk): "neutral" | "info" | "warning" {
  if (risk === "act_as_user") return "warning"
  if (risk === "write") return "info"
  return "neutral"
}
