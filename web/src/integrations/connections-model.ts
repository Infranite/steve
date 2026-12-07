/** Pure, platform-agnostic view model for Connections by capability domain and Connection Detail.
 * Zero runtime imports so `node --test` executes it directly without a bundler. */
import type {
  AreaId,
  CapState,
  DomainId,
  IConnection,
  IInstallation,
  ILinkedSummary,
  IProvider,
  Integrations,
  MissingRow,
} from "../api/integrations.ts"

export const DOMAIN_ORDER: readonly DomainId[] = ["im", "calendar", "docs", "directory", "mail", "repo", "tasks"]

const AREA_TO_DOMAIN: Record<string, DomainId> = {
  channel: "im",
  send_as_you: "im",
  calendar: "calendar",
  docs: "docs",
  sheets: "docs",
  directory: "directory",
  mail: "mail",
  repo: "repo",
  tasks: "tasks",
  approval: "tasks",
  minutes: "tasks",
}

export const domainOfArea = (area: AreaId): DomainId => AREA_TO_DOMAIN[area] ?? "im"

export const connectionHref = (id: string, focus?: DomainId): string =>
  connectionHrefWithBase("#/integrations", id, focus)

/** Builds a connection detail hash under a specific base (`#/settings/myconn`, `#/settings/connections`, or `#/integrations`). */
export const connectionHrefWithBase = (base: string, id: string, focus?: DomainId): string => {
  const clean = base.replace(/\/+$/, "")
  return `${clean}/connections/${encodeURIComponent(id)}${focus ? `?focus=${focus}` : ""}`
}

/** Scope filter splitting personal (`我的连接`) and workspace-shared (`连接与账号`) connections. */
export type ConnectionScope = "all" | "mine" | "shared"

/** Classifies a connection into personal (`true`, acting as you -> 我的连接) vs shared/company (`false`, -> 连接与账号).
 *  Matches `steve-modules/src/accounts/connections/integration.rs::identity_kind` (`"bot" | "app" => "steve"`) while
 *  respecting `owner.is_me` so org/team-owned mailboxes and calendars stay in shared `连接与账号`.
 *  Strictly partitions every connection so none is duplicated or dropped across the two pages. */
export function isPersonalConnection(c: IConnection, installationKind?: "steve" | "you"): boolean {
  if (c.identity === "bot" || c.identity === "app") return false
  if (c.identity === "self") return true
  if (c.owner !== undefined) return Boolean(c.owner.is_me)
  if (installationKind !== undefined) return installationKind === "you"
  return true
}

export type ConnectionAttention =
  | { kind: "not_installed" }
  | { kind: "reauth" }
  | { kind: "revoked" }
  | { kind: "error"; message: string }
  | { kind: "paused" }
  | { kind: "missing"; count: number }
  | { kind: "sync_error"; count: number }

export type ResolvedConnection = {
  connection: IConnection
  providerId: string
  providerName: string
  provider: IProvider
  installation: IInstallation | null
  domains: DomainId[]
  missingCount: number
  attention: ConnectionAttention | null
}

export type DomainEntry = {
  resolved: ResolvedConnection
  linked: ILinkedSummary | null
  attention: ConnectionAttention | null
}

export type DomainSection = {
  id: DomainId
  entries: DomainEntry[]
  connectableProviders: IProvider[]
}

export type ConnectionsViewModel = {
  active: DomainSection[]
  unconnected: DomainSection[]
  all: ResolvedConnection[]
  attention: ResolvedConnection[]
}

const GENERIC_TRANSPORT_PROVIDER = "ext_ws"
const SEARCH_THRESHOLD_CONNECTIONS = 4
const SEARCH_THRESHOLD_DOMAINS = 3

/** Number of distinct missing permissions reported on one connection (from detail or cap states). */
export function missingPermissionsCount(c: IConnection): number {
  const detailMissing = (c.detail as { missing?: MissingRow[] } | undefined)?.missing
  if (Array.isArray(detailMissing)) return detailMissing.length
  const scopes = new Set<string>()
  for (const cap of c.capabilities) {
    for (const s of cap.missing_scopes) scopes.add(s)
  }
  return scopes.size
}

/** Domain a detail-level missing permission row belongs to, preventing e.g. missing Feishu
 * directory scopes from badging a healthy IM row. */
function missingRowDomain(row: MissingRow, fallback: DomainId): DomainId {
  if (row.level === "directory" || row.scope.startsWith("contact:")) return "directory"
  if (row.scope.startsWith("calendar:") || row.scope.startsWith("cal.")) return "calendar"
  if (row.scope.startsWith("mail:") || row.scope.startsWith("mail.")) return "mail"
  if (
    row.scope.startsWith("docs:")
    || row.scope.startsWith("docx:")
    || row.scope.startsWith("drive:")
    || row.scope.startsWith("wiki:")
    || row.scope.startsWith("sheets:")
    || row.scope.startsWith("bitable:")
  ) return "docs"
  if (row.scope.startsWith("task:") || row.scope.startsWith("approval:") || row.scope.startsWith("vc:")) return "tasks"
  if (row.scope.startsWith("im:") || row.scope.startsWith("msg.")) return "im"
  return fallback
}

/** Abnormal attention state for a connection, or `null` when healthy (healthy rows show no badge). */
export function connectionAttention(c: IConnection, domain?: DomainId): ConnectionAttention | null {
  if (!c.installed) return { kind: "not_installed" }
  if (c.status === "reauth") return { kind: "reauth" }
  if (c.status === "revoked") return { kind: "revoked" }
  if (c.status === "error") return { kind: "error", message: c.health.last_error }
  if (c.status === "paused") return { kind: "paused" }

  const relevantLinked = domain
    ? (c.linked ?? []).filter((l) => l.domain === domain)
    : (c.linked ?? [])
  const syncErrors = relevantLinked.reduce((sum, l) => sum + (l.errors ?? 0), 0)
  if (syncErrors > 0) return { kind: "sync_error", count: syncErrors }

  if (domain) {
    const domainCaps = c.capabilities.filter((cap) => cap.state !== "planned" && domainOfArea(cap.area) === domain)
    const missingInDomain = new Set<string>()
    for (const cap of domainCaps) {
      if (cap.state === "missing") {
        for (const s of cap.missing_scopes) missingInDomain.add(s)
      }
    }
    const detailMissing = (c.detail as { missing?: MissingRow[] } | undefined)?.missing
    if (Array.isArray(detailMissing)) {
      const fallback = primaryDomainOf(c)
      for (const row of detailMissing) {
        if (missingRowDomain(row, fallback) === domain) missingInDomain.add(row.scope)
      }
    }
    if (missingInDomain.size > 0) return { kind: "missing", count: missingInDomain.size }
    if (domainCaps.some((cap) => cap.state === "missing")) return { kind: "missing", count: 1 }
    return null
  }

  const missing = missingPermissionsCount(c)
  if (missing > 0) return { kind: "missing", count: missing }
  return null
}

function primaryDomainOf(c: IConnection): DomainId {
  const firstLive = c.capabilities.find((cap) => cap.state !== "planned")
  if (firstLive) return domainOfArea(firstLive.area)
  const firstLinked = c.linked?.find((l) => l.count > 0)
  if (firstLinked) return firstLinked.domain
  return "im"
}

/**
 * Capability domains into which `c` projects.
 * - Includes every non-planned capability (`on`, `missing`, AND `off`) so turning a capability off
 *   never hides the connection from that domain's filter when the user wants to re-enable it.
 * - Also includes domains with real linked objects (`count > 0`), and falls back to the provider's
 *   supported domains when the adapter is uninstalled so a connection never disappears.
 */
export function domainsOfConnection(c: IConnection, provider: IProvider): DomainId[] {
  const set = new Set<DomainId>()
  for (const cap of c.capabilities) {
    if (cap.state !== "planned") set.add(domainOfArea(cap.area))
  }
  for (const link of c.linked ?? []) {
    if (link.count > 0) set.add(link.domain)
  }
  if (set.size === 0) {
    for (const a of provider.areas) {
      if (a.state === "supported") set.add(domainOfArea(a.area))
    }
  }
  if (set.size === 0) set.add("im")
  return DOMAIN_ORDER.filter((d) => set.has(d))
}

function providersSupportingDomain(providers: IProvider[], domain: DomainId): IProvider[] {
  const matching = providers.filter((p) =>
    p.areas.some((a) => a.state === "supported" && domainOfArea(a.area) === domain),
  )
  const concrete = matching.filter((p) => p.id !== GENERIC_TRANSPORT_PROVIDER)
  return concrete.length > 0 ? concrete : matching
}

/** Whether to show search and domain filter controls on the overview (stays quiet when small). */
export function shouldShowBrowseControls(model: ConnectionsViewModel): boolean {
  return model.all.length >= SEARCH_THRESHOLD_CONNECTIONS || model.active.length >= SEARCH_THRESHOLD_DOMAINS
}

export function linkedForDomain(c: IConnection, domain: DomainId): ILinkedSummary | null {
  return (c.linked ?? []).find((l) => l.domain === domain) ?? null
}

/** Builds the ordered domain projection and flat connection list from `GET /connections/integrations`. */
export function buildConnectionsModel(x: Integrations, scope: ConnectionScope = "all"): ConnectionsViewModel {
  const instByConn = new Map<string, IInstallation>()
  const kindByConn = new Map<string, "steve" | "you">()
  for (const inst of x.installations) {
    for (const id of inst.identities) {
      instByConn.set(id.connection.id, inst)
      kindByConn.set(id.connection.id, id.kind)
    }
  }

  const seen = new Set<string>()
  const all: ResolvedConnection[] = []
  for (const p of x.providers) {
    for (const c of p.connections) {
      if (seen.has(c.id)) continue
      seen.add(c.id)
      const personal = isPersonalConnection(c, kindByConn.get(c.id))
      if (scope === "mine" && !personal) continue
      if (scope === "shared" && personal) continue
      const providerId = c.provider || p.id
      const providerName = c.provider_name || p.name
      all.push({
        connection: c,
        providerId,
        providerName,
        provider: p,
        installation: instByConn.get(c.id) ?? null,
        domains: domainsOfConnection(c, p),
        missingCount: missingPermissionsCount(c),
        attention: connectionAttention(c),
      })
    }
  }

  const domainIds: DomainId[] = x.domains?.length
    ? x.domains.map((d) => d.id).filter((id): id is DomainId => (DOMAIN_ORDER as readonly string[]).includes(id))
    : [...DOMAIN_ORDER]

  const active: DomainSection[] = []
  const unconnected: DomainSection[] = []

  for (const id of domainIds) {
    const entries: DomainEntry[] = all
      .filter((r) => r.domains.includes(id))
      .map((resolved) => ({
        resolved,
        linked: linkedForDomain(resolved.connection, id),
        attention: connectionAttention(resolved.connection, id),
      }))
    const connectableProviders = providersSupportingDomain(x.providers, id)
    if (entries.length > 0) {
      active.push({ id, entries, connectableProviders })
    } else if (connectableProviders.length > 0) {
      unconnected.push({ id, entries: [], connectableProviders })
    }
  }

  const attention = all.filter((r) => r.attention !== null)
  return { active, unconnected, all, attention }
}

export type ConnectionsFilter = {
  query: string
  domain: DomainId | "all"
  onlyAttention: boolean
  domainLabels?: Partial<Record<DomainId, string>>
}

/** Build the connection subtitle from the provider, plugin, and the connection's own tenant target.
 * Never inherits `owner.name` (the linked workspace/contact party), avoiding cross-platform org leaks. */
export function connectionSubline(r: ResolvedConnection): string {
  const c = r.connection
  const parts: string[] = [r.providerName]
  if (c.plugin_id && c.plugin_id !== r.providerId) parts.push(c.plugin_id)
  const tenant = c.tenant_name?.trim()
  if (tenant && tenant !== c.name.trim() && tenant !== r.providerName) parts.push(tenant)
  return parts.join(" · ")
}

function matchesQuery(r: ResolvedConnection, q: string, domainLabels?: Partial<Record<DomainId, string>>): boolean {
  if (!q) return true
  const c = r.connection
  const parts = [
    c.name,
    c.handle,
    r.providerName,
    r.providerId,
    c.adapter,
    c.adapter_name,
    c.plugin_id ?? "",
    c.tenant_name ?? "",
    ...r.domains.map((d) => domainLabels?.[d] ?? d),
  ]
  return parts.some((s) => s.toLowerCase().includes(q))
}

export function filterDomainSections(
  model: ConnectionsViewModel,
  filter: ConnectionsFilter,
): { active: DomainSection[]; unconnected: DomainSection[] } {
  const q = filter.query.trim().toLowerCase()
  const active: DomainSection[] = []
  for (const sec of model.active) {
    if (filter.domain !== "all" && sec.id !== filter.domain) continue
    const entries = sec.entries.filter((e) => {
      if (filter.onlyAttention && !e.attention) return false
      return matchesQuery(e.resolved, q, filter.domainLabels)
    })
    if (entries.length > 0) active.push({ ...sec, entries })
  }
  const unconnected: DomainSection[] = filter.onlyAttention
    ? []
    : model.unconnected.filter((sec) => {
        if (filter.domain !== "all" && sec.id !== filter.domain) return false
        if (!q) return true
        const dLabel = (filter.domainLabels?.[sec.id] ?? sec.id).toLowerCase()
        return (
          dLabel.includes(q) ||
          sec.connectableProviders.some((p) => p.name.toLowerCase().includes(q) || p.id.toLowerCase().includes(q))
        )
      })
  return { active, unconnected }
}

export function filterAccountConnections(
  model: ConnectionsViewModel,
  filter: ConnectionsFilter,
): ResolvedConnection[] {
  const q = filter.query.trim().toLowerCase()
  return model.all.filter((r) => {
    if (filter.domain !== "all" && !r.domains.includes(filter.domain)) return false
    if (filter.onlyAttention && !r.attention) return false
    return matchesQuery(r, q, filter.domainLabels)
  })
}

export function findResolvedConnection(x: Integrations, connId: string): ResolvedConnection | null {
  return buildConnectionsModel(x).all.find((r) => r.connection.id === connId) ?? null
}

/** Sibling connection in the same installation (e.g. bot paired with your own account). */
export function siblingConnections(x: Integrations, target: ResolvedConnection): ResolvedConnection[] {
  if (!target.installation) return []
  const ids = new Set(target.installation.identities.map((i) => i.connection.id))
  ids.delete(target.connection.id)
  if (ids.size === 0) return []
  return buildConnectionsModel(x).all.filter((r) => ids.has(r.connection.id))
}

/** Non-planned capability states of a connection belonging to a given domain. */
export function capabilitiesInDomain(c: IConnection, domain: DomainId): CapState[] {
  return c.capabilities.filter((cap) => cap.state !== "planned" && domainOfArea(cap.area) === domain)
}

const AREA_CAP_MATCHERS: Partial<Record<AreaId, (code: string) => boolean>> = {
  channel: (code) => code === "msg.receive" || code === "msg.send",
  send_as_you: (code) => code === "msg.send_as_user",
  calendar: (code) => code.startsWith("cal."),
  mail: (code) => code.startsWith("mail."),
  repo: (code) => code.startsWith("repo."),
  directory: (code) => code.startsWith("directory."),
}

/**
 * Atomic capability codes toggleable for `cap.area`, strictly filtered against `availableCaps`.
 * Rendering one switch per code guarantees that disabling and re-enabling a read-only connection
 * never silently grants a write capability (such as `repo.write`, `mail.send`, or `msg.send`).
 */
export function areaAvailableCodes(cap: CapState, availableCaps: readonly string[]): string[] {
  const match = AREA_CAP_MATCHERS[cap.area]
  if (!match) return []
  return availableCaps.filter(match)
}

/** Pure transition for toggling a single atomic capability code against `availableCaps`. */
export function toggleSingleCap(
  enabledCaps: readonly string[],
  availableCaps: readonly string[],
  code: string,
  on: boolean,
): string[] {
  const base = enabledCaps.filter((c) => availableCaps.includes(c))
  if (!availableCaps.includes(code)) return base
  return on
    ? (base.includes(code) ? base : [...base, code])
    : base.filter((c) => c !== code)
}

/** Whether `handle` is worth displaying beside `name` (skips duplicates and opaque internal ids). */
export function displayableHandle(c: IConnection): string | null {
  const h = c.handle.trim()
  if (!h || h === c.name.trim()) return null
  if (/^[a-z0-9._-]+:(id|stable):/i.test(h)) return null
  return h
}

/** Whether `c` is a live, installed bot-identity connection. */
export function isActiveBotConnection(
  c: Pick<IConnection, "identity" | "installed" | "status">,
): boolean {
  return c.identity === "bot" && c.installed && c.status !== "revoked"
}

/**
 * Concrete IM providers that declare a built-in bot adapter (`identity: "bot"`) yet have no
 * active bot connection in the workspace, so the IM section can offer a visible add-bot action.
 */
export function providersMissingBot(
  providers: readonly IProvider[],
  domain: DomainId,
): IProvider[] {
  if (domain !== "im") return []
  return providers.filter(
    (p) =>
      p.id !== GENERIC_TRANSPORT_PROVIDER &&
      p.adapters.some((a) => a.identity === "bot") &&
      !p.connections.some((c) => isActiveBotConnection(c)),
  )
}

export type ProviderIdentityLayout<P> = {
  split: boolean
  hasBuiltInBotAdapter: boolean
  hasActiveBot: boolean
  expandBuiltInBotGuide: boolean
  botInstallations: IInstallation[]
  selfInstallations: IInstallation[]
  botPlugins: P[]
  selfPlugins: P[]
}

/**
 * Splits a provider page cleanly into Bot (built-in app / bot plugin) and As-you (service-hosted
 * plugin / self identity) sections strictly from declared adapter and connection identities.
 */
export function buildProviderIdentityLayout<P>(
  provider: IProvider,
  installations: readonly IInstallation[],
  plugins: readonly P[],
  getIdentities: (plugin: P) => readonly ("self" | "bot")[] | undefined,
): ProviderIdentityLayout<P> {
  const providerAdapters = new Set(provider.adapters.map((a) => a.id))
  const hasBuiltInBotAdapter = provider.adapters.some((a) => a.identity === "bot")
  const hasActiveBot = provider.connections.some((c) => isActiveBotConnection(c))
  const botInstallations: IInstallation[] = []
  const selfInstallations: IInstallation[] = []

  for (const inst of installations) {
    const isService = inst.identities.some((i) => !providerAdapters.has(i.connection.adapter))
    const hasBot = inst.identities.some((i) => i.connection.identity === "bot")
    if (isService && !hasBot) selfInstallations.push(inst)
    else botInstallations.push(inst)
  }

  const botPlugins: P[] = []
  const selfPlugins: P[] = []
  for (const entry of plugins) {
    const ids = getIdentities(entry) ?? []
    if (ids.length > 0 && ids.every((id) => id === "bot")) botPlugins.push(entry)
    else selfPlugins.push(entry)
  }

  return {
    split: hasBuiltInBotAdapter && (selfPlugins.length > 0 || selfInstallations.length > 0),
    hasBuiltInBotAdapter,
    hasActiveBot,
    expandBuiltInBotGuide: hasBuiltInBotAdapter && !hasActiveBot,
    botInstallations,
    selfInstallations,
    botPlugins,
    selfPlugins,
  }
}

/** Index of the last Feishu connection in an IM domain entry list (`-1` when absent). Uses structured `providerId`. */
export function feishuQuietInsertIndex(entries: readonly DomainEntry[]): number {
  for (let i = entries.length - 1; i >= 0; i--) {
    if (entries[i].resolved.providerId === "feishu") return i
  }
  return -1
}

/** Index of the last Feishu connection in an account-view list (`-1` when absent). Uses structured `providerId`. */
export function feishuQuietAccountInsertIndex(accounts: readonly ResolvedConnection[]): number {
  for (let i = accounts.length - 1; i >= 0; i--) {
    if (accounts[i].providerId === "feishu") return i
  }
  return -1
}
