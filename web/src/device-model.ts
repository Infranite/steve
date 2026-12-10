/* The devices pages' one reading of the Hub's inventory: the device rows (/api/devices: limits, accepting work, the
 * Hub's own Node) and the Node registry (/api/nodes: pairing, link, upgrade) merged into one NodeView per Node, the
 * one status a Node shows, and the figures the pages print. Pure, so the overview, the lists, a Node's page and the
 * map all say the same thing; web/test/device-model.test.mjs pins it. Imports use .ts so node --test loads it. */
import type { NodeUpgradeFailure, NodeUpgradeStep, NodeUpgradeTransientError, RDevice, RLocalNodeUpdating, RNode, RNodeBoundBot, RNodeUpgrade, RNodeUpgradeRun, RNodeUpgradeTransfer, RVitals } from "./api.ts"
import { bytesLine, formatBytes, percentOf } from "./devices-install.ts"
import type { NodeLinkMode } from "./gen/NodeLinkMode.ts"
import type { NodeProtocolOlder } from "./gen/NodeProtocolOlder.ts"
import type { RootCategory } from "./gen/RootCategory.ts"
import type { VolumeLocation } from "./gen/VolumeLocation.ts"
import { t } from "./i18n/index.ts"
import { longDur } from "./i18n/format.ts"

const MIN = 60_000, DAY = 86_400_000

/** the Hub's own Node, as /api/nodes and the device rows name it */
export const LOCAL_NODE = "local"
/** Drain wait threshold (ms) after which Devices escalates the local Node switch prompt to a warning
 *  (matches Rust `LOCAL_DRAIN_NOTICE_AFTER` = 180 s: ordinary interactive turns finish within 3 min,
 *  while longer runs surface an explicit "Switch now" warning). */
export const LOCAL_DRAIN_NOTICE_AFTER_MS = 180_000
/** a load, memory or disk fill at or above this turns amber */
export const FILL_WARN = 0.75
/** … and at or above this, red */
export const FILL_BAD = 0.9
/** a client not seen for longer than this is dimmed and listed under "not used lately" */
export const CLIENT_STALE_MS = 7 * DAY
/** … and longer than this is flagged "unused for 30+ days" (a token likewise) */
export const CLIENT_UNUSED_MS = 30 * DAY

/** the upgrade phases after which nothing more happens on its own */
const SETTLED = new Set(["succeeded", "failed", "rolled_back", "abandoned", "unknown"])
const FAILED = new Set(["failed", "rolled_back", "unknown"])
/** Pre-switch upgrade phases that can still be cancelled by the instance owner. */
export const UPGRADE_CANCELLABLE_PHASES = new Set(["preparing", "staging", "staged", "draining"])
/** Standard per-Node Hub download rate-limit presets in bytes/sec (powers of 1024 matching `formatBytes`). */
export const UPGRADE_RATE_LIMIT_PRESETS_BPS = [
  256 * 1024,
  512 * 1024,
  1024 * 1024,
  2 * 1024 * 1024,
  5 * 1024 * 1024,
  10 * 1024 * 1024,
  25 * 1024 * 1024,
  50 * 1024 * 1024,
] as const

export function canCancelUpgradePhase(phase: string | null | undefined): boolean {
  return !!phase && UPGRADE_CANCELLABLE_PHASES.has(phase)
}

export function formatUpgradeRateLimit(bps: number | null | undefined): string {
  if (bps == null || !Number.isFinite(bps) || bps <= 0) return t("devices:upgrade.rateLimitUnlimited")
  return `${formatBytes(bps)}/s`
}

export function upgradeRetryHint(
  u: (Pick<RNodeUpgrade, "auto_retry"> & { policy?: RNodeUpgrade["policy"] }) | null | undefined,
): string {
  const ar = u?.auto_retry
  if (!ar) return t("devices:upgrade.noRetry")
  if (ar.will_retry) {
    return t("devices:upgrade.autoRetryScheduled", {
      attempt: Math.min(ar.attempts + 1, ar.max_attempts),
      max: ar.max_attempts,
    })
  }
  if (ar.attempts >= ar.max_attempts && (u?.policy == null || u.policy === "auto")) {
    return t("devices:upgrade.autoRetryExhausted", { max: ar.max_attempts })
  }
  return t("devices:upgrade.noRetry")
}

export type NodeView = {
  /** the Node's id (`local` for the Hub's own) */
  id: string
  name: string
  local: boolean
  device?: RDevice
  node?: RNode
  state: RNode["state"]
  linked: boolean
  linkMode?: NodeLinkMode
  protocolOlder?: NodeProtocolOlder | null
  paused: boolean
  running?: number
  waiting?: number
  max?: number
  lastSeen?: number | null
  linkError?: { at: number; error: string } | null
  /** the release it runs, when it said */
  version?: string | null
  /** the Hub release reported alongside this Node */
  hubVersion?: string | null
  /** Live replacement drain state for the colocated local service Node. */
  localUpdating?: RLocalNodeUpdating | null
  fingerprint?: string
  autoArchived?: boolean
  sessions30d?: number
  queuedSessions?: number
  exclusiveBotCount?: number
  boundBots?: RNodeBoundBot[]
}

/** True when this Node's live link only serves the frozen upgrade channel due to protocol mismatch. */
export function isUpgradeOnlyLink(v: Pick<NodeView, "linked" | "linkMode" | "node">): boolean {
  return v.linked && (v.linkMode === "upgrade_only" || v.node?.link_mode === "upgrade_only")
}

/** True when the colocated local service Node has waited past LOCAL_DRAIN_NOTICE_AFTER_MS for active turns. */
export function localDrainLongWait(u: RLocalNodeUpdating | null | undefined, now = Date.now()): boolean {
  return !!u && !u.switching && u.running > 0 && u.draining_since != null && now - u.draining_since >= LOCAL_DRAIN_NOTICE_AFTER_MS
}

/** One NodeView per Node: the Hub's own first, then the paired ones as the registry lists them. A device row is
 *  joined to a Node only by the node_id it declares, never by name or role. */
export function nodeViews(devices: readonly RDevice[], nodes: readonly RNode[] | null, hubVersion = "", localUpdating?: RLocalNodeUpdating | null): NodeView[] {
  const out: NodeView[] = []
  const localDevices = devices.filter((d) => d.node_id === LOCAL_NODE)
  const localDevice = localDevices.length === 1 ? localDevices[0] : undefined
  const localNode = nodes?.find((n) => n.local)
  if (localDevice || localNode) {
    const resolvedLocalUpdating = localUpdating !== undefined ? localUpdating : (localNode?.local_updating ?? null)
    out.push({
      id: LOCAL_NODE, name: localDevice?.name ?? localNode!.name, local: true, device: localDevice, node: localNode,
      state: localNode?.state ?? "active", linked: localNode ? localNode.linked : localDevice?.connected !== false,
      linkMode: localNode?.link_mode ?? "normal", protocolOlder: localNode?.protocol_older ?? null,
      paused: localDevice ? localDevice.status === "paused" : localNode?.state === "paused",
      running: localDevice?.running ?? localNode?.running, waiting: localDevice?.waiting ?? localNode?.waiting,
      max: localDevice?.max_sessions ?? localNode?.max_sessions, lastSeen: localNode?.last_seen, linkError: localNode?.link_error ?? null,
      version: localNode?.node_version ?? (hubVersion || localDevice?.version || null),
      hubVersion: localNode?.hub_version ?? (hubVersion || null),
      localUpdating: resolvedLocalUpdating,
      fingerprint: localNode?.fingerprint,
      autoArchived: localNode?.auto_archived,
      sessions30d: localNode?.sessions_30d,
      queuedSessions: localNode?.queued_sessions,
      exclusiveBotCount: localNode?.exclusive_bot_count,
      boundBots: localNode?.bound_bots,
    })
  }
  const seen = new Set<string>([LOCAL_NODE])
  for (const n of nodes ?? []) {
    if (n.local || seen.has(n.node_id)) continue
    seen.add(n.node_id)
    const device = devices.find((d) => d.node_id === n.node_id)
    out.push({
      id: n.node_id, name: n.name, local: false, device, node: n, state: n.state, linked: n.linked,
      linkMode: n.link_mode ?? "normal", protocolOlder: n.protocol_older ?? null, paused: n.state === "paused",
      running: n.running, waiting: n.waiting, max: n.max_sessions, lastSeen: n.last_seen, linkError: n.link_error ?? null,
      version: n.upgrade?.stale ? null : (n.node_version ?? null),
      hubVersion: n.hub_version ?? (hubVersion || null),
      fingerprint: n.fingerprint,
      autoArchived: n.auto_archived,
      sessions30d: n.sessions_30d,
      queuedSessions: n.queued_sessions,
      exclusiveBotCount: n.exclusive_bot_count,
      boundBots: n.bound_bots,
    })
  }
  return out
}

/** the Node a route or an old link names: by Node id, else by the device id of its row */
export function findNode(views: readonly NodeView[], id: string): NodeView | undefined {
  return views.find((v) => v.id === id) ?? views.find((v) => v.device?.id === id)
}

/** Requester sentinel written by the Hub for automatic fleet upgrades (matches Rust `NODE_UPGRADE_REQUESTER_HUB`). */
export const NODE_UPGRADE_REQUESTER_HUB = "hub"

export type NodeStatusKind = "revoked" | "pending" | "offline" | "upgrading" | "rolledBack" | "upgradeFailed" | "paused" | "outdated" | "queued" | "online"
/** ok: nothing to say · warn: wants you · bad: went wrong · info: under way · off: not there · neutral: by your choice */
export type StatusTone = "ok" | "warn" | "bad" | "info" | "off" | "neutral"
export type NodeStatus = { kind: NodeStatusKind; tone: StatusTone; since?: number | null; reason?: NonNullable<RNode["offline"]>["reason"]; phase?: string; version?: string; from?: string | null; n?: number; failureStep?: NodeUpgradeStep }

/** Whether a failed run actually switched to the candidate release and fell back. */
export function isUpgradeRolledBack(run: Pick<RNodeUpgradeRun, "phase" | "failure">): boolean {
  return run.phase === "rolled_back" || run.failure?.switched === true
}

/** A failed run only describes the Node while it is still the current attempt: the Node is still on its prior
 *  release (a hand reinstall moves it on) and the run aimed at the Hub's release (once the Hub moves on, the Node is
 *  simply behind again). An unknown Hub version (development build) does not retire it. */
function stillFailedUpgrade(n: NodeView, latest: RNodeUpgradeRun, hubVersion: string) {
  return FAILED.has(latest.phase) && n.version !== latest.version && n.version === (latest.from_version ?? n.version) && (!hubVersion || latest.version === hubVersion)
}

/** The one state a Node shows, the first that holds in this order: unpaired, fingerprint to confirm, offline,
 *  upgrading, upgrade failed (rolled back or stopped pre-switch), not taking new work, can upgrade, queued, online. */
export function nodeStatus(n: NodeView, hubVersion = ""): NodeStatus {
  if (n.state === "revoked") return { kind: "revoked", tone: "off" }
  if (n.state === "pending") return { kind: "pending", tone: "warn" }
  if (!n.linked) return { kind: "offline", tone: "off", since: n.node?.offline?.since ?? n.lastSeen ?? n.linkError?.at ?? null, reason: n.node?.offline?.reason }
  if (n.local && n.localUpdating) {
    return {
      kind: "upgrading",
      tone: "info",
      phase: n.localUpdating.switching ? "switching" : "draining",
      version: n.localUpdating.to_version || n.hubVersion || hubVersion || undefined,
    }
  }
  const u = n.node?.upgrade, latest = u?.latest
  if (latest && !SETTLED.has(latest.phase)) return { kind: "upgrading", tone: "info", phase: latest.phase, version: latest.version }
  if (latest && stillFailedUpgrade(n, latest, hubVersion)) {
    const rolledBack = isUpgradeRolledBack(latest)
    return {
      kind: rolledBack ? "rolledBack" : "upgradeFailed",
      tone: "bad",
      phase: latest.phase,
      version: latest.version,
      from: latest.from_version ?? n.version ?? null,
      failureStep: latest.failure?.step,
    }
  }
  const effectiveHub = n.hubVersion || hubVersion
  if (n.paused) return { kind: "paused", tone: "neutral" }
  if (isUpgradeOnlyLink(n)) return { kind: "outdated", tone: u?.reason === "manual" ? "bad" : "warn", version: u?.can === false ? undefined : effectiveHub || undefined }
  const target = u?.reason === "outdated" ? effectiveHub || undefined : undefined
  if (u?.reason === "outdated" || (!u && !n.local && n.version && effectiveHub && n.version !== effectiveHub)) return { kind: "outdated", tone: "warn", version: target ?? effectiveHub }
  if ((n.waiting ?? 0) > 0) return { kind: "queued", tone: "warn", n: n.waiting }
  return { kind: "online", tone: "ok" }
}

/** the status as words, for a badge (online says nothing more than its dot) */
export function statusText(s: NodeStatus, now = Date.now()): string {
  switch (s.kind) {
    case "offline":
      if (s.reason && s.since != null) return t("devices:status.offlineFor", { time: longDur(Math.max(0, now - s.since)) })
      return s.since ? t("devices:status.offline", { ago: agoText(s.since, now) }) : t("devices:status.offlineNever")
    case "upgrading": return t("devices:status.upgrading", { phase: t(`device:upgrade.phase.${s.phase as "draining"}`, { defaultValue: s.phase }) })
    case "upgradeFailed": return t(s.phase === "unknown" ? "devices:status.upgradeUnknown" : "devices:status.upgradeFailed")
    case "outdated": return s.version ? t("devices:status.outdated", { version: s.version }) : t("devices:status.outdatedUnknown")
    case "queued": return t("devices:status.queued", { n: s.n ?? 0 })
    default: return t(`devices:status.${s.kind}`)
  }
}

/** Translate the Hub's code; old Hubs only include optional raw diagnostics. */
export function offlineReason(v: NodeView): string {
  if (v.linked) return ""
  const code = v.node?.offline?.reason
  if (code) return t(`devices:offlineReason.${code}`, { defaultValue: t("devices:offlineReason.unreachable") })
  return v.linkError?.error.split(":")[0] ?? ""
}

/** the tone a fill (0–1) is drawn in: amber from FILL_WARN, red from FILL_BAD */
export const fillTone = (x: number | null | undefined): "wait" | "bad" | undefined => (x == null ? undefined : x >= FILL_BAD ? "bad" : x >= FILL_WARN ? "wait" : undefined)

const GIB = 2 ** 30
/** CPU load: the 1-minute load average over the logical cores, as a whole percentage */
export function loadPct(l: RVitals["latest"] | null | undefined): number | null {
  return l?.load && l.cpus && l.cpus > 0 && Number.isFinite(l.load[0]) ? Math.round((l.load[0] / l.cpus) * 100) : null
}
/** memory in use, as a whole percentage */
export function memPct(l: RVitals["latest"] | null | undefined): number | null {
  return l?.mem_total && l.mem_available != null && l.mem_available >= 0 && l.mem_available <= l.mem_total ? Math.round((1 - l.mem_available / l.mem_total) * 100) : null
}
/** whole GB, as the pages print sizes */
export const gbOf = (bytes: number) => Math.round(bytes / GIB)
/** a number with one decimal at most, for a load: 5.88623046875 → 5.9 */
export const one = (x: number) => Math.round(x * 10) / 10
export type DiskVolumeView = {
  id: string
  name: string
  mountPoint: string
  free: number
  total: number
  used: number
  freeBytes: number
  totalBytes: number
  isPrimary: boolean
  locations: VolumeLocation[]
}

/** Reported physical volumes, fullest first; falls back to grouping reported roots by volume/mount point when volume summaries are absent. */
export function diskVolumes(l: RVitals["latest"] | null | undefined): DiskVolumeView[] {
  if (!l) return []
  const out: DiskVolumeView[] = []
  if (l.volumes && l.volumes.length > 0) {
    for (const v of l.volumes) {
      if (!(v.total > 0 && v.free >= 0 && v.free <= v.total)) continue
      out.push({
        id: v.volume_id || v.mount_point || v.name,
        name: v.name || v.mount_point || v.volume_id,
        mountPoint: v.mount_point,
        free: gbOf(v.free),
        total: gbOf(v.total),
        used: 1 - v.free / v.total,
        freeBytes: v.free,
        totalBytes: v.total,
        isPrimary: !!v.is_primary,
        locations: v.locations ?? [],
      })
    }
  } else {
    const grouped = new Map<string, {
      id: string
      name: string
      mountPoint: string
      free: number
      total: number
      locs: Map<RootCategory, Set<string>>
    }>()
    for (const r of l.roots ?? []) {
      if (!(r.total > 0 && r.free >= 0 && r.free <= r.total)) continue
      const key = r.volume_id || r.mount_point || r.root
      let g = grouped.get(key)
      if (!g) {
        g = {
          id: key,
          name: r.volume_name || r.display || r.mount_point || r.root,
          mountPoint: r.mount_point || r.root,
          free: r.free,
          total: r.total,
          locs: new Map(),
        }
        grouped.set(key, g)
      } else {
        g.free = Math.min(g.free, r.free)
        g.total = Math.max(g.total, r.total)
      }
      const cat: RootCategory = r.category ?? "other"
      let set = g.locs.get(cat)
      if (!set) { set = new Set(); g.locs.set(cat, set) }
      set.add(r.root)
    }
    for (const g of grouped.values()) {
      const locations: VolumeLocation[] = [...g.locs.entries()].map(([kind, set]) => ({
        kind,
        path: set.size === 1 ? [...set][0] : undefined,
        count: set.size,
      }))
      out.push({
        id: g.id,
        name: g.name,
        mountPoint: g.mountPoint,
        free: gbOf(g.free),
        total: gbOf(g.total),
        used: 1 - g.free / g.total,
        freeBytes: g.free,
        totalBytes: g.total,
        isPrimary: false,
        locations,
      })
    }
  }
  return out.sort((a, b) => b.used - a.used || (b.isPrimary ? 1 : 0) - (a.isPrimary ? 1 : 0) || a.name.localeCompare(b.name))
}

/** The physical volumes (or grouped root fallbacks), fullest first: free and total in GB and the fill ratio. */
export function disks(l: RVitals["latest"] | null | undefined) {
  return diskVolumes(l).map((v) => ({
    root: v.mountPoint || v.id,
    name: v.name,
    free: v.free,
    total: v.total,
    used: v.used,
  }))
}

/** "刚刚", "N 分钟前", "N 小时前", "N 天前": 45 seconds and less is now */
export function agoText(ts: number, now = Date.now()): string {
  const d = Math.max(0, now - ts)
  if (d < 45_000) return t("common:time.justNow")
  const m = Math.max(1, Math.round(d / MIN))
  if (m < 60) return t("common:time.minutesAgo", { count: m })
  if (m < 1440) return t("common:time.hoursAgo", { count: Math.round(m / 60) })
  return t("common:time.daysAgo", { count: Math.round(m / 1440) })
}

export type RouteKey = "local" | "lan" | "tailnet" | "tailcat" | "https" | "public" | "proxy"
const ROUTES: Record<string, RouteKey> = { loopback: "local", local: "local", lan: "lan", tailnet: "tailnet", tailcat: "tailcat", https: "https", public: "public", proxy: "proxy" }
/** a route as the Hub records it (`loopback`, `lan`, `tailnet`, `proxy`, `public`, with `+tls`), read */
export function routeOf(r: string | null | undefined): { key: RouteKey | null; raw: string; tls: boolean } {
  const [base = "", tls] = (r ?? "").split("+")
  return { key: ROUTES[base] ?? null, raw: base, tls: tls === "tls" }
}
/** the same as words: "局域网 · TLS"; an unknown route as it came, none as "unknown" */
export function routeLabel(r: string | null | undefined): string {
  const { key, raw, tls } = routeOf(r)
  if (!raw) return t("devices:route.unknown")
  return (key ? t(`devices:route.${key}`) : raw) + (tls ? " · TLS" : "")
}

export type ClientAge = "fresh" | "stale" | "unused"
/** how lately a client (or a token) was used: fresh, not used for CLIENT_STALE_MS, or for CLIENT_UNUSED_MS */
export function ageOf(last: number | null | undefined, created: number, now = Date.now()): ClientAge {
  const idle = now - (last ?? created)
  return idle > CLIENT_UNUSED_MS ? "unused" : idle > CLIENT_STALE_MS ? "stale" : "fresh"
}

export type ClientKind = "browser" | "phone" | "mac" | "cli" | "other"
/** what a client is, for its icon and its words: the kind it signed in as */
export function clientKind(kind: string, platform = ""): ClientKind {
  if (kind === "web") return /ios|iphone|ipad|android/i.test(platform) ? "phone" : "browser"
  if (kind === "ios" || kind === "android") return "phone"
  if (kind === "mac") return "mac"
  if (kind === "cli") return "cli"
  return "other"
}

/** Rust's names of a system and an architecture (`node.host`), as people say them */
const OS_NAMES: Record<string, string> = { macos: "macOS", linux: "Linux", windows: "Windows", freebsd: "FreeBSD" }
const ARCH_NAMES: Record<string, string> = { aarch64: "arm64" }
export type HostKind = "mac" | "linux" | "windows" | "other"
export type HostFacts = { os: string | null; kind: HostKind; arch: string | null; cpus: number | null; memGb: number | null; hostname: string | null }
/** What a Node's machine is: the host it reported (a remote Node, newer releases), else the Hub's device row for its own
 *  machine; the cores and memory from the host, else from its last sample. Nothing is guessed from a name. */
export function hostOf(v: NodeView, l?: RVitals["latest"] | null): HostFacts {
  const h = v.node?.host
  let os: string | null = null
  if (h) {
    const base = h.os_name || OS_NAMES[h.os] || h.os
    os = h.os_version && !base.includes(h.os_version) ? `${base} ${h.os_version}` : base
  } else if (v.local && v.device?.os) os = v.device.os
  const said = `${h?.os ?? ""} ${os ?? ""}`
  const kind: HostKind = /mac|darwin/i.test(said) ? "mac" : /linux|ubuntu|debian|fedora|centos|alpine|arch/i.test(said) ? "linux" : /windows/i.test(said) ? "windows" : "other"
  const mem = h?.mem_total ?? l?.mem_total
  return { os, kind, arch: h?.arch ? ARCH_NAMES[h.arch] ?? h.arch : null, cpus: h?.cpus ?? l?.cpus ?? null, memGb: mem ? gbOf(mem) : null, hostname: h?.hostname ?? null }
}
/** "macOS 26.1 · arm64 · 12 核 · 36 GB": what is known, in that order (a size the system line already names is not repeated) */
export function hostLine(f: HostFacts): string {
  const gb = f.memGb ? t("devices:vitals.gb", { n: f.memGb }) : ""
  return [f.os, f.arch, f.cpus ? t("devices:hub.cores", { n: f.cpus }) : "", gb && !f.os?.includes(gb) ? gb : ""].filter(Boolean).join(" · ")
}

/** the route of the link a Node came in on, as the devices pages name it: the Hub's own is on this machine; tailcat and a
 *  proxy by what they came through; otherwise where its machine is, a public one by whether it is HTTPS. Unknown: null. */
export function linkRoute(v: NodeView): RouteKey | null {
  if (v.local) return "local"
  const l = v.node?.link
  if (!l) return null
  if (l.via === "tailcat") return "tailcat"
  if (l.via === "proxy") return "proxy"
  return ({ loopback: "local", lan: "lan", tailnet: "tailnet", public: l.tls ? "https" : "public" } as const)[l.route as "lan"] ?? null
}
/** the latest round trip to a remote Node in ms: its link's last call, else its last sample (none for the Hub's own) */
export function rttOf(v: NodeView, l?: RVitals["latest"] | null): number | null {
  if (v.local) return null
  const ms = v.node?.link?.latency_ms ?? l?.rtt_ms
  return ms == null || !Number.isFinite(ms) ? null : Math.round(ms)
}

/** the five steps of a Hub-managed upgrade, as the version card draws them */
export const UPGRADE_STEPS = ["preparing", "staging", "draining", "switching", "linking"] as const
const STEP_OF: Record<string, number> = { preparing: 0, staging: 1, staged: 2, draining: 2, switching: 3 }
export type StepState = "done" | "active" | "todo" | "bad" | "back"
export type UpgradeCard =
  | { kind: "builtIn" }
  | { kind: "builtInUpdating"; updating: RLocalNodeUpdating; from: string | null; to: string }
  | { kind: "none" } | { kind: "devHub" } | { kind: "unknown" }
  | { kind: "running"; run: RNodeUpgradeRun; steps: StepState[] }
  | { kind: "offline"; last: string | null }
  | { kind: "failed"; run: RNodeUpgradeRun; rolledBack: boolean; steps: StepState[] | null }
  | { kind: "outdated"; from: string | null; to: string; lastCancelled?: RNodeUpgradeRun }
  | { kind: "manual"; from: string | null; to: string; behind: boolean }
  | { kind: "current"; last: RNodeUpgradeRun | null }

/** Computes the 5-step bar states for a settled failure when the stopping step or rollback is known. */
export function upgradeFailureSteps(run: Pick<RNodeUpgradeRun, "phase" | "failure">): StepState[] | null {
  if (isUpgradeRolledBack(run)) return ["done", "done", "done", "bad", "back"]
  const step = run.failure?.step
  const idx = step && step !== "unknown" ? UPGRADE_STEPS.indexOf(step) : -1
  if (idx < 0) return null
  return UPGRADE_STEPS.map((_, i) => (i < idx ? "done" : i === idx ? "bad" : "todo"))
}

const RESUMABLE_FAILURE_CODES = new Set<string>(["stage_stall", "download_stall", "stage_conflict"])

/** Allowlist of staging failures where the Node still keeps `.partial-<sha256>` on disk for resume. */
export function canResumeUpgradeFailure(failure: RNodeUpgradeRun["failure"] | null | undefined): boolean {
  return failure?.step === "staging" && RESUMABLE_FAILURE_CODES.has(failure.code)
}

/** True only when the owner cancelled during `staging` (`.partial-<sha256>` preserved on disk). */
export function canResumeCancelledUpgrade(run: Pick<RNodeUpgradeRun, "phase" | "cancelled_from"> | null | undefined): boolean {
  return run?.phase === "abandoned" && run.cancelled_from === "staging"
}

/** What a Node's version card says, one of: built into the Hub; an upgrade under way (and its step); offline (its last
 *  version); the last upgrade failed (rolled back or stopped pre-switch); behind and upgradable from here; upgraded only on its own machine;
 *  on the Hub's build; or nothing to say (a development Hub, not asked yet). A failed run reads as in
 *  nodeStatus. A rollback marks the switch step bad with fallback; pre-switch structured failures mark their step bad. */
export function upgradeCard(v: NodeView, hubVersion = ""): UpgradeCard {
  if (v.local && v.localUpdating) {
    return {
      kind: "builtInUpdating",
      updating: v.localUpdating,
      from: v.localUpdating.from_version ?? v.version ?? null,
      to: v.localUpdating.to_version || v.hubVersion || hubVersion || "",
    }
  }
  if (v.local) return { kind: "builtIn" }
  const u = v.node?.upgrade
  if (!u) return { kind: "none" }
  const latest = u.latest ?? null
  if (latest && !SETTLED.has(latest.phase)) {
    const at = STEP_OF[latest.phase] ?? 0
    return { kind: "running", run: latest, steps: UPGRADE_STEPS.map((_, i) => (i < at ? "done" : i === at ? "active" : "todo")) }
  }
  if (!v.linked) return { kind: "offline", last: v.version ?? null }
  if (latest && stillFailedUpgrade(v, latest, hubVersion)) {
    return { kind: "failed", run: latest, rolledBack: isUpgradeRolledBack(latest), steps: upgradeFailureSteps(latest) }
  }
  const to = hubVersion || (u.stale ? "" : u.build?.version) || ""
  if (u.reason === "outdated" && u.can) {
    const lastCancelled = latest?.phase === "abandoned" && (!to || latest.version === to) ? latest : undefined
    return { kind: "outdated", from: v.version ?? null, to, ...(lastCancelled ? { lastCancelled } : {}) }
  }
  if (u.reason === "manual") {
    const behind = (!!v.version && !!hubVersion && v.version !== hubVersion)
      || (isUpgradeOnlyLink(v) && (v.protocolOlder ?? v.node?.protocol_older) !== "hub")
    return { kind: "manual", from: v.version ?? null, to, behind }
  }
  if (u.reason === "current") return { kind: "current", last: latest?.phase === "succeeded" ? latest : null }
  return { kind: u.reason === "hub_dev_build" ? "devHub" : "unknown" }
}

/** Rust release target triple inferred from a Node's reported host info, or a clear placeholder when unknown. */
export function manualUpdateTarget(v: NodeView): string {
  const host = v.node?.host
  const os = host?.os?.toLowerCase() ?? ""
  const arch = host?.arch?.toLowerCase() ?? ""
  if (os === "macos" && arch === "aarch64") return "aarch64-apple-darwin"
  if (os === "linux" && (arch === "x86_64" || arch === "amd64")) return "x86_64-unknown-linux-gnu"
  if (os === "linux" && (arch === "aarch64" || arch === "arm64")) return "aarch64-unknown-linux-gnu"
  return "<target>"
}

/** Complete, executable fallback steps for updating a Node manually from its verified installer archive
 *  (which bundles `bin/steve` alongside `bin/steve-node`, unlike the runtime archive). */
export function manualUpdateCommand(v: NodeView, hubVersion = ""): string {
  const ver = (hubVersion || v.hubVersion || "").trim() || "<version>"
  const target = manualUpdateTarget(v)
  const archive = `steve-${ver}-${target}-installer.tar.gz`
  const dir = `$HOME/.steve-node/releases/${ver}`
  const isMac = hostOf(v).kind === "mac"
  const lines = [
    `mkdir -p "${dir}"`,
    `tar -xzf "${archive}" -C "${dir}"`,
  ]
  if (isMac) {
    lines.push(
      `"${dir}/bin/steve" node update --home "$HOME/.steve-node" --release "${dir}"`,
      `# LaunchAgent → boot service (run once if not yet migrated):`,
      `# "${dir}/bin/steve" node enable-boot --home "$HOME/.steve-node"`,
    )
  } else {
    lines.push(
      `"${dir}/bin/steve" node stop --home "$HOME/.steve-node"`,
      `"${dir}/bin/steve" node update --home "$HOME/.steve-node" --release "${dir}"`,
      `"${dir}/bin/steve" node start --home "$HOME/.steve-node"`,
    )
  }
  return lines.join("\n")
}

export type NodeAlert = { tone: "bad" | "warn"; kind: "rolledBack" | "upgradeFailed" | "manual" | "outdated" | "pending" | "offline"; text: string }
/** At most two lines a Node's card leads with, the one that must be dealt with first: what went wrong (an upgrade that
 *  failed or rolled back; a Node too far behind to upgrade from here), then what wants a step (behind and upgradable, a
 *  fingerprint to confirm, offline). An upgrade under way is the status badge's to say. Nothing to say: none. */
export function nodeAlerts(v: NodeView, hubVersion = "", now = Date.now()): NodeAlert[] {
  const out: NodeAlert[] = []
  const effectiveHub = v.hubVersion || hubVersion
  const s = nodeStatus(v, effectiveHub), card = upgradeCard(v, effectiveHub)
  if (v.local && localDrainLongWait(v.localUpdating, now)) {
    out.push({
      tone: "warn",
      kind: "outdated",
      text: t("devices:upgrade.localDrainLongCard", {
        count: v.localUpdating!.running,
        time: longDur(Math.max(0, now - v.localUpdating!.draining_since!)),
      }),
    })
  }
  if (s.kind === "rolledBack") out.push({ tone: "bad", kind: "rolledBack", text: t("devices:upgrade.failedTitle", { to: s.version ?? "", from: s.from ?? "" }) })
  if (s.kind === "upgradeFailed") {
    const key = s.phase === "unknown"
      ? "devices:upgrade.failedTitleUnknown"
      : s.failureStep === "staging"
        ? "devices:upgrade.failedTitleStaging"
        : "devices:upgrade.failedTitleNoSwitch"
    out.push({ tone: "bad", kind: "upgradeFailed", text: t(key, { to: s.version ?? "", from: s.from ?? "" }) })
  }
  if (isUpgradeOnlyLink(v) && s.kind !== "upgrading" && s.kind !== "rolledBack" && s.kind !== "upgradeFailed") {
    const older = v.protocolOlder ?? v.node?.protocol_older ?? null
    out.push({
      tone: "bad",
      kind: card.kind === "manual" ? "manual" : "outdated",
      text: older === "hub"
        ? t("devices:card.upgradeRequiredHub", { from: v.version ?? "?", to: effectiveHub || "?" })
        : v.version && effectiveHub
          ? t("devices:card.upgradeRequired", { from: v.version, to: effectiveHub })
          : t("devices:card.upgradeRequiredUnknown"),
    })
  } else {
    if (card.kind === "manual" && card.behind) out.push({ tone: "bad", kind: "manual", text: t("devices:card.manual", { v: card.from ?? "", hub: card.to }) })
    if (s.kind === "pending") out.push({ tone: "warn", kind: "pending", text: t("devices:card.pending") })
    if (s.kind === "offline") out.push({ tone: "warn", kind: "offline", text: s.reason ? offlineReason(v) : v.linkError ? t("devices:card.offlineWhy", { ago: agoText(v.linkError.at, now), why: v.linkError.error }) : t("devices:node.offlineNote") })
    if (card.kind === "outdated") out.push({ tone: "warn", kind: "outdated", text: t("devices:card.outdated", { v: card.from ?? "?", hub: card.to }) })
  }
  return out.slice(0, 2)
}

/** a fingerprint is read in groups of this many hex digits, as `steve-node` prints it */
export const FP_GROUP = 4
/** the hex digits of a fingerprint as typed or pasted: case, spaces, dashes and the words around it fall away */
export const fpDigits = (text: string) => text.toLowerCase().replace(/fingerprint|sha256:/g, "").replace(/[^0-9a-f]/g, "")
/** a fingerprint in its groups of four */
export const fpGroups = (fp: string) => fpDigits(fp).match(new RegExp(`.{1,${FP_GROUP}}`, "g")) ?? []
/** How the groups typed so far compare with the fingerprint the Hub received: each group `match`, `wrong` (complete and
 *  different) or `open`; `all` only when every group of the whole fingerprint matches. */
export function fpCheck(typed: readonly string[], fp: string): { groups: ("match" | "wrong" | "open")[]; all: boolean; wrong: number } {
  const want = fpGroups(fp)
  const groups = want.map((g, i) => { const got = fpDigits(typed[i] ?? ""); return got.length < g.length ? "open" as const : got === g ? "match" as const : "wrong" as const })
  return { groups, all: want.length > 0 && groups.every((g) => g === "match"), wrong: groups.filter((g) => g === "wrong").length }
}
/** what was pasted, spread over the groups from group `from` on (a whole fingerprint always from the first) */
export function fpSpread(typed: readonly string[], text: string, from: number, groups: number): string[] {
  const d = fpDigits(text), out = Array.from({ length: groups }, (_, i) => typed[i] ?? "")
  const start = d.length >= groups * FP_GROUP ? 0 : from
  for (let i = 0; i * FP_GROUP < d.length && start + i < groups; i++) out[start + i] = d.slice(i * FP_GROUP, (i + 1) * FP_GROUP)
  return out
}

export type UpgradeTransferView = {
  waiting: boolean
  unpacking: boolean
  percent: number | undefined
  line: string
  via: string | undefined
  restarts: number
}

export const SHA_PREVIEW_LEN = 12

const tk = (key: string, options?: Record<string, unknown>) => String(t(key as never, options as never))

function formatFailureDur(ms: number): string {
  const clamped = Math.max(0, ms)
  if (clamped < MIN) return t("common:dur.seconds", { count: Math.max(1, Math.round(clamped / 1000)) })
  const totalSecs = Math.round(clamped / 1000)
  if (totalSecs < 3600) {
    const m = Math.floor(totalSecs / 60), s = totalSecs % 60
    return s === 0 ? t("common:dur.minutes", { count: m }) : t("common:dur.minSec", { m, s })
  }
  const totalMins = Math.round(clamped / MIN)
  const h = Math.floor(totalMins / 60), m = totalMins % 60
  return m === 0 ? t("common:dur.hours", { count: h }) : t("common:dur.hourMin", { h, m })
}

function failureStepLabel(step: NodeUpgradeStep): string {
  switch (step) {
    case "preparing": return t("devices:upgrade.step.preparing")
    case "staging": return t("devices:upgrade.step.staging")
    case "draining": return t("devices:upgrade.step.draining")
    case "switching": return t("devices:upgrade.step.switching")
    case "linking": return t("devices:upgrade.step.linking")
    case "unknown": return t("devices:upgrade.step.unknown")
  }
}

/** Headline distinguishing pre-switch stops, post-switch rollbacks, and unknown switch outcomes. */
export function upgradeFailureTitle(
  run: Pick<RNodeUpgradeRun, "phase" | "version" | "from_version" | "failure">,
  fallbackFrom?: string | null,
): string {
  const from = run.from_version ?? fallbackFrom ?? "?"
  const to = run.version
  if (isUpgradeRolledBack(run)) return t("devices:upgrade.failedTitle", { to, from })
  if (run.phase === "unknown") return t("devices:upgrade.failedTitleUnknown", { to, from })
  if (run.failure?.step === "staging") return t("devices:upgrade.failedTitleStaging", { to, from })
  return t("devices:upgrade.failedTitleNoSwitch", { to, from })
}

function transientErrorLabel(kind: NodeUpgradeTransientError | null | undefined): string | null {
  switch (kind) {
    case "tunnel_failed": return t("devices:upgrade.failure.transient.tunnelFailed")
    case "tls_error": return t("devices:upgrade.failure.transient.tlsError")
    case "connect_failed": return t("devices:upgrade.failure.transient.connectFailed")
    case "read_timeout": return t("devices:upgrade.failure.transient.readTimeout")
    case "rate_limited": return t("devices:upgrade.failure.transient.rateLimited")
    case "server_error": return t("devices:upgrade.failure.transient.serverError")
    case "stream_interrupted": return t("devices:upgrade.failure.transient.streamInterrupted")
    case "unknown":
    case null:
    case undefined:
      return null
  }
}

/** Localized plain-prose explanation of a structured upgrade failure (`null` for rows without structured failure metadata). */
export function upgradeFailureReason(
  failure: NodeUpgradeFailure | null | undefined,
): string | null {
  if (!failure) return null
  const via = failure.path === "http"
    ? t("devices:upgrade.transferViaHttp")
    : failure.path === "link"
      ? t("devices:upgrade.transferViaLink")
      : null
  const dur = failure.duration_ms != null ? formatFailureDur(failure.duration_ms) : "—"
  const total = failure.total != null ? formatBytes(failure.total) : "—"
  switch (failure.code) {
    case "stage_stall": {
      const done = formatBytes(failure.done ?? 0)
      return via
        ? t("devices:upgrade.failure.stageStall", { via, done, total, duration: dur })
        : t("devices:upgrade.failure.stageStallNoPath", { done, total, duration: dur })
    }
    case "unpack_timeout": {
      const finishedTotal = failure.total != null ? formatBytes(failure.total) : formatBytes(failure.done ?? 0)
      return via
        ? t("devices:upgrade.failure.unpackTimeout", { via, total: finishedTotal, duration: dur })
        : t("devices:upgrade.failure.unpackTimeoutNoPath", { total: finishedTotal, duration: dur })
    }
    case "download_stall": {
      const offset = formatBytes(failure.offset ?? failure.done ?? 0)
      const cause = transientErrorLabel(failure.transient_error)
      if (cause) {
        return via
          ? t("devices:upgrade.failure.downloadStallCause", { via, offset, total, duration: dur, cause })
          : t("devices:upgrade.failure.downloadStallCauseNoPath", { offset, total, duration: dur, cause })
      }
      return via
        ? t("devices:upgrade.failure.downloadStall", { via, offset, total, duration: dur })
        : t("devices:upgrade.failure.downloadStallNoPath", { offset, total, duration: dur })
    }
    case "download_failed":
      return failure.offset != null || failure.done != null
        ? t("devices:upgrade.failure.downloadFailedAt", { offset: formatBytes(failure.offset ?? failure.done ?? 0), total })
        : t("devices:upgrade.failure.downloadFailed")
    case "clock_skew":
      return failure.skew_ms != null
        ? t("devices:upgrade.failure.clockSkew", { duration: formatFailureDur(Math.abs(failure.skew_ms)) })
        : t("devices:upgrade.failure.clockSkewPlain")
    case "auth_refused":
      return t("devices:upgrade.failure.authRefused")
    case "stage_conflict":
      return t("devices:upgrade.failure.stageConflict")
    case "redirect_refused":
      return t("devices:upgrade.failure.redirectRefused")
    case "local_storage":
      return t("devices:upgrade.failure.localStorage")
    case "checksum_mismatch":
      return failure.expected_sha256 && failure.actual_sha256
        ? t("devices:upgrade.failure.checksumMismatch", {
            expected: failure.expected_sha256.slice(0, SHA_PREVIEW_LEN),
            actual: failure.actual_sha256.slice(0, SHA_PREVIEW_LEN),
          })
        : t("devices:upgrade.failure.checksumMismatchPlain")
    case "size_mismatch":
      return failure.done != null && failure.total != null
        ? t("devices:upgrade.failure.sizeMismatch", { done: formatBytes(failure.done), total: formatBytes(failure.total) })
        : t("devices:upgrade.failure.sizeMismatchPlain")
    case "unpack_failed":
      return t("devices:upgrade.failure.unpackFailed")
    case "prepare_failed":
      return t("devices:upgrade.failure.prepareFailed")
    case "stage_refused":
      return t("devices:upgrade.failure.stageRefused")
    case "drain_timeout":
      return t("devices:upgrade.failure.drainTimeout", { count: failure.running_turns ?? 0, duration: dur })
    case "switch_refused":
      return t("devices:upgrade.failure.switchRefused")
    case "switch_unknown":
      return t("devices:upgrade.failure.switchUnknown")
    case "rolled_back":
      return t("devices:upgrade.failure.rolledBack")
    case "rollback_failed_health":
      return t("devices:upgrade.failure.rollbackFailedHealth")
    case "hub_restarted":
      return t("devices:upgrade.failure.hubRestarted")
    case "hub_restarted_unknown":
      return t("devices:upgrade.failure.hubRestartedUnknown")
    case "node_failed":
      return t("devices:upgrade.failure.nodeFailed", { step: failureStepLabel(failure.step) })
    case "unknown":
      return t("devices:upgrade.failure.unknown", { step: failureStepLabel(failure.step) })
  }
}

/** Human-readable initiator phrase resolved strictly from server-supplied requester fields. */
export function upgradeInitiatorText(
  run: Pick<RNodeUpgradeRun, "requested_by" | "requested_by_name" | "requested_by_self">,
): string {
  if (run.requested_by === NODE_UPGRADE_REQUESTER_HUB) {
    return t("devices:upgrade.byHub")
  }
  if (run.requested_by_self === true) {
    return t("devices:upgrade.byYou")
  }
  const explicitName = run.requested_by_name?.trim()
  if (explicitName) {
    return t("devices:upgrade.by", { who: explicitName })
  }
  return t("devices:upgrade.byUnknown")
}

/** Human summary of a Node upgrade's active staging transfer (`bytesLine` + percent + channel). */
export function upgradeTransferSummary(
  transfer: RNodeUpgradeTransfer | null | undefined,
): UpgradeTransferView | null {
  if (!transfer) return null
  const waiting = transfer.done === 0 && transfer.path == null
  const unpacking = transfer.total > 0 && transfer.done >= transfer.total
  const percent = transfer.total > 0 ? percentOf(transfer) : undefined
  const line = waiting ? t("devices:upgrade.transferWaiting") : bytesLine(transfer, tk)
  const via = transfer.path === "http"
    ? t("devices:upgrade.transferViaHttp")
    : transfer.path === "link"
      ? t("devices:upgrade.transferViaLink")
      : undefined
  return { waiting, unpacking, percent, line, via, restarts: transfer.restarts }
}
