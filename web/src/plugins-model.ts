/* Pure view-model helpers for 设置 · 插件 (web/src/plugins.tsx): deterministic grouping,
 * search/filter, runtime/companion health rollup, version rollback eligibility, uninstall impact
 * summary, and platform-agnostic destination routing. Kept DOM-free so unit tests verify every
 * contract directly under Node. */
import type {
  Plugin,
  PluginCapabilityRisk,
  PluginCompanionScope,
  PluginDomainId,
  PluginInstance,
  PluginLinkedSummary,
  PluginState,
  PluginStore,
  PluginText,
  PluginVersionSummary,
  PluginsView,
} from "./api/plugins.ts"

export type PluginTab = "installed" | "store" | "sources"
export type PluginKindFilter = "all" | "provider" | "driver" | "theme"
export type PluginKindGroupKey = "provider" | "driver" | "theme" | "other"
export type PluginInstalledGroupBy = "kind" | "domain"
export type PluginCapabilityFacet = "all" | PluginDomainId | "driver" | "theme"
export type PluginDomainGroupKey = PluginDomainId | "driver" | "theme" | "other"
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

const KIND_ORDER: readonly PluginKindGroupKey[] = ["provider", "driver", "theme", "other"]

/** Canonical capability domain display order shared with Connections (#/integrations). */
export const PLUGIN_DOMAIN_ORDER: readonly PluginDomainId[] = [
  "im",
  "calendar",
  "docs",
  "directory",
  "mail",
  "repo",
  "tasks",
]

const FACET_ORDER: readonly Exclude<PluginCapabilityFacet, "all">[] = [
  ...PLUGIN_DOMAIN_ORDER,
  "driver",
  "theme",
]

const DOMAIN_GROUP_ORDER: readonly PluginDomainGroupKey[] = [
  ...PLUGIN_DOMAIN_ORDER,
  "driver",
  "theme",
  "other",
]

/** Polling cadence (ms) while a plugin instance or companion daemon is starting or backing off. */
export const PLUGIN_UNSETTLED_POLL_MS = 5000

/** Maximum capability pills rendered directly on an installed plugin card before collapsing into `+N`. */
export const INSTALLED_CARD_CAPABILITY_LIMIT = 4

/** Maximum capability pills rendered directly on a store catalog card before collapsing into `+N`. */
export const STORE_CARD_CAPABILITY_LIMIT = 3

/** Maximum theme validation errors shown inline on a refused theme card. */
export const THEME_REFUSED_ERROR_LIMIT = 3

/** Minimum installed plugins before surfacing Installed tab search & grouping controls. */
export const INSTALLED_BROWSE_THRESHOLD = 2

const BYTES_PER_KB = 1024
const BYTES_PER_MB = BYTES_PER_KB * 1024
const BYTES_PER_GB = BYTES_PER_MB * 1024

/** Stable composite identifier for a plugin scoped to its source store. */
export const pluginEntryKey = (storeId: string, pluginId: string): string => `${storeId}/${pluginId}`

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

/** Map a declared capability id (e.g. `im.receive`, `calendar.read`) to its canonical capability domain. */
export function domainOfCapabilityId(id: string): PluginDomainId | null {
  const prefix = id.split(".")[0]?.toLowerCase() ?? ""
  switch (prefix) {
    case "im":
    case "channel":
    case "msg":
    case "chat":
    case "messaging":
      return "im"
    case "calendar":
    case "cal":
      return "calendar"
    case "docs":
    case "doc":
    case "wiki":
    case "drive":
    case "search":
    case "sheets":
    case "knowledge":
      return "docs"
    case "directory":
    case "contacts":
    case "org":
      return "directory"
    case "mail":
    case "email":
    case "imap":
      return "mail"
    case "repo":
    case "git":
    case "github":
      return "repo"
    case "tasks":
    case "task":
    case "meetings":
    case "minutes":
    case "approvals":
    case "approval":
    case "okr":
      return "tasks"
    default:
      return null
  }
}

/** Derive a plugin's ordered capability domains from Hub `domains`, declared capabilities, and linked summaries. */
export function domainsOfPlugin(plugin: Plugin): PluginDomainId[] {
  const found = new Set<PluginDomainId>()
  for (const d of plugin.domains ?? []) {
    if ((PLUGIN_DOMAIN_ORDER as readonly string[]).includes(d)) found.add(d)
  }
  for (const c of plugin.capabilities ?? []) {
    const d = domainOfCapabilityId(c.id)
    if (d) found.add(d)
  }
  for (const l of plugin.linked_totals ?? []) {
    if (l.count > 0 || (l.errors ?? 0) > 0) found.add(l.domain)
  }
  for (const conn of plugin.connections) {
    for (const l of conn.linked ?? []) {
      if (l.count > 0 || (l.errors ?? 0) > 0) found.add(l.domain)
    }
  }
  if (found.size === 0 && plugin.kind === "provider" && plugin.platform) {
    const fallback = domainOfCapabilityId(plugin.platform)
    if (fallback) found.add(fallback)
  }
  return PLUGIN_DOMAIN_ORDER.filter((d) => found.has(d))
}

/** Return the filter facets matched by a plugin (capability domains for providers; `driver` / `theme` for software types). */
export function facetsOfPlugin(plugin: Plugin): Exclude<PluginCapabilityFacet, "all">[] {
  if (plugin.kind === "driver") return ["driver"]
  if (plugin.kind === "theme") return ["theme"]
  return domainsOfPlugin(plugin)
}

/** Compute only the filter chips actually represented in `entries`, with accurate counts, in canonical order. */
export function availableFilterFacets(
  entries: PluginEntry[],
): { id: Exclude<PluginCapabilityFacet, "all">; count: number }[] {
  const counts = new Map<Exclude<PluginCapabilityFacet, "all">, number>()
  for (const { plugin } of entries) {
    for (const f of new Set(facetsOfPlugin(plugin))) {
      counts.set(f, (counts.get(f) ?? 0) + 1)
    }
  }
  return FACET_ORDER
    .map((id) => ({ id, count: counts.get(id) ?? 0 }))
    .filter((item) => item.count > 0)
}

/** Compute only the capability domains actually represented in store `entries`, with counts, in canonical order. */
export function availableStoreDomains(entries: PluginEntry[]): { id: PluginDomainId; count: number }[] {
  const counts = new Map<PluginDomainId, number>()
  for (const { plugin } of entries) {
    if (!plugin.listed) continue
    for (const d of new Set(domainsOfPlugin(plugin))) {
      counts.set(d, (counts.get(d) ?? 0) + 1)
    }
  }
  return PLUGIN_DOMAIN_ORDER
    .map((id) => ({ id, count: counts.get(id) ?? 0 }))
    .filter((item) => item.count > 0)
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

/** Group installed plugins by capability domain (multi-domain providers appear under each domain they serve). */
export function groupInstalledByDomain(
  entries: PluginEntry[],
): { key: PluginDomainGroupKey; entries: PluginEntry[] }[] {
  const buckets = new Map<PluginDomainGroupKey, PluginEntry[]>()
  for (const key of DOMAIN_GROUP_ORDER) buckets.set(key, [])
  for (const entry of entries) {
    if (!entry.plugin.installed) continue
    const facets = facetsOfPlugin(entry.plugin)
    if (facets.length === 0) {
      buckets.get("other")!.push(entry)
    } else {
      for (const f of facets) buckets.get(f)!.push(entry)
    }
  }
  return DOMAIN_GROUP_ORDER
    .map((key) => ({ key, entries: buckets.get(key)! }))
    .filter((group) => group.entries.length > 0)
}

/** Filter installed plugins by search text and capability/type chip. */
export function filterInstalledEntries(
  entries: PluginEntry[],
  opts: {
    query: string
    facet: PluginCapabilityFacet
    locale: string
    facetLabels?: Partial<Record<Exclude<PluginCapabilityFacet, "all">, string>>
  },
): PluginEntry[] {
  const q = opts.query.trim().toLowerCase()
  return entries.filter(({ plugin }) => {
    if (!plugin.installed) return false
    const facets = facetsOfPlugin(plugin)
    if (opts.facet !== "all" && !facets.includes(opts.facet)) return false
    if (!q) return true
    const haystack = [
      plugin.id,
      resolvePluginText(plugin.name, opts.locale),
      resolvePluginText(plugin.name, "en"),
      resolvePluginText(plugin.summary, opts.locale),
      resolvePluginText(plugin.summary, "en"),
      plugin.platform ?? "",
      resolvePluginText(plugin.platform_name, opts.locale),
      ...facets.flatMap((f) => [f, opts.facetLabels?.[f] ?? ""]),
      ...(plugin.capabilities ?? []).flatMap((c) => [c.id, resolvePluginText(c.label, opts.locale)]),
      ...plugin.connections.map((c) => c.account_name ?? ""),
    ]
      .join(" ")
      .toLowerCase()
    return haystack.includes(q)
  })
}

/** Filter listed store plugins by search text, kind chip, capability domain chip, and optional source store id. */
export function filterStoreEntries(
  entries: PluginEntry[],
  opts: {
    query: string
    kind: PluginKindFilter
    domain?: PluginDomainId | "all"
    storeId: string | null
    locale: string
    domainLabels?: Partial<Record<PluginDomainId, string>>
  },
): PluginEntry[] {
  const q = opts.query.trim().toLowerCase()
  const domain = opts.domain ?? "all"
  return entries.filter(({ store, plugin }) => {
    if (!plugin.listed) return false
    if (opts.storeId && store.id !== opts.storeId) return false
    if (opts.kind !== "all" && plugin.kind !== opts.kind) return false
    const domains = domainsOfPlugin(plugin)
    if (domain !== "all" && !domains.includes(domain)) return false
    if (!q) return true
    const haystack = [
      plugin.id,
      resolvePluginText(plugin.name, opts.locale),
      resolvePluginText(plugin.name, "en"),
      resolvePluginText(plugin.summary, opts.locale),
      resolvePluginText(plugin.summary, "en"),
      plugin.platform ?? "",
      resolvePluginText(plugin.platform_name, opts.locale),
      ...domains.flatMap((d) => [d, opts.domainLabels?.[d] ?? ""]),
      ...(plugin.capabilities ?? []).flatMap((c) => [c.id, resolvePluginText(c.label, opts.locale)]),
    ]
      .join(" ")
      .toLowerCase()
    return haystack.includes(q)
  })
}

/** Aggregate linked summaries for a plugin (preferring Hub `linked_totals`, falling back to per-connection `linked`). */
export function pluginLinkedTotals(plugin: Plugin): PluginLinkedSummary[] {
  if (plugin.linked_totals && plugin.linked_totals.length > 0) {
    return plugin.linked_totals.filter((l) => l.count > 0 || (l.errors ?? 0) > 0)
  }
  const byDomain = new Map<PluginDomainId, { count: number; active?: number; errors?: number; href: string; sources: number }>()
  for (const conn of plugin.connections) {
    for (const item of conn.linked ?? []) {
      if (item.count <= 0 && (item.errors ?? 0) <= 0) continue
      const cur = byDomain.get(item.domain)
      if (!cur) {
        byDomain.set(item.domain, {
          count: item.count,
          active: item.active,
          errors: item.errors,
          href: item.href,
          sources: 1,
        })
      } else {
        cur.count += item.count
        cur.sources += 1
        if (item.active !== undefined) cur.active = (cur.active ?? 0) + item.active
        if (item.errors !== undefined) cur.errors = (cur.errors ?? 0) + item.errors
      }
    }
  }
  return PLUGIN_DOMAIN_ORDER.flatMap((domain) => {
    const acc = byDomain.get(domain)
    if (!acc) return []
    const href = domain === "im" && acc.sources > 1 ? "#/channels" : acc.href
    return [{ domain, count: acc.count, active: acc.active, errors: acc.errors, href }]
  })
}

/** Whether an installed plugin's health warrants surfacing a status badge (healthy states stay quiet). */
export function isAbnormalHealth(health: PluginHealthKind, themeRefused = false): boolean {
  if (themeRefused) return true
  return health === "waiting" || health === "stopped" || health === "needs_config" || health === "starting"
}

/** Whether a process state is abnormal and should surface on a connection/companion row. */
export function isAbnormalProcessState(state: PluginState): boolean {
  return state !== "running"
}

/** Canonical link from a plugin connection row to Connection Detail (#/integrations/connections/:id). */
export function connectionDetailHref(connectionId: string | null, fallbackAccountId?: string): string {
  if (connectionId) return `#/integrations/connections/${encodeURIComponent(connectionId)}`
  if (fallbackAccountId) return `#/accounts/${encodeURIComponent(fallbackAccountId)}`
  return "#/integrations"
}

/** Format a private data byte footprint into compact human-readable units. */
export function formatBytesCompact(bytes: number): string {
  if (bytes < BYTES_PER_KB) return `${bytes} B`
  if (bytes < BYTES_PER_MB) return `${Math.max(1, Math.round(bytes / BYTES_PER_KB))} KB`
  if (bytes < BYTES_PER_GB) return `${(bytes / BYTES_PER_MB).toFixed(1)} MB`
  return `${(bytes / BYTES_PER_GB).toFixed(1)} GB`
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
export function versionHistory(plugin: Plugin): PluginVersionSummary[] {
  if (plugin.versions && plugin.versions.length > 0) return plugin.versions
  const version = plugin.installed?.version ?? plugin.version
  if (!version) return []
  return [
    {
      version,
      protocol: 1,
      compatible: !plugin.unsupported,
      available: plugin.available,
      has_companion: Boolean(plugin.installed?.has_companion || plugin.has_companion),
    },
  ]
}

/** Determine whether the owner can switch/install a specific version row in the detail sheet. */
export function canSwitchVersion(
  plugin: Plugin,
  target: PluginVersionSummary,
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
