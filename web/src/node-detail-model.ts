/* Pure view model for a single Node's 3-tab page (#/settings/mydevices/nodes/<id>[/<tab>]).
 * Centralizes URL parsing, unified L0 attention rules across My devices & Node tabs,
 * per-tab badges, and sanitized diagnostic snapshots (node --test loads .ts directly). */
import type { NodeUpgradeStep, RNodeHarnessReport, RVitals } from "./api.ts"
import type { HarnessDegradedReason } from "./gen/HarnessDegradedReason.ts"
import type { NodeProtocolOlder } from "./gen/NodeProtocolOlder.ts"
import { hostOf, isUpgradeOnlyLink, linkRoute, localDrainLongWait, nodeStatus, offlineReason, upgradeCard, type NodeView } from "./device-model.ts"
import {
  availableUpgradableHarnesses,
  effectiveAutoUpgrade,
  effectiveTakeover,
  supportsAutoUpgrade,
  type HarnessUpdates,
} from "./harness-update-status.ts"
import { harnessState } from "./node-harness-model.ts"

export const NODE_TABS = ["overview", "harness", "settings"] as const
export type NodeTab = (typeof NODE_TABS)[number]

/** Valid 3-tab segment from the URL hash; unknown or missing falls back to overview. */
export function parseNodeTab(segment?: string | null): NodeTab {
  return segment && (NODE_TABS as readonly string[]).includes(segment) ? (segment as NodeTab) : "overview"
}

/** Canonical link to a Node's page, optionally targeting one of the 3 tabs. */
export function nodeHref(id: string, tab: NodeTab = "overview"): string {
  const base = "#/settings/mydevices/nodes/" + encodeURIComponent(id)
  return tab === "overview" ? base : `${base}/${tab}`
}

export type NodeActionKind =
  | "pending"
  | "offline"
  | "unconfined"
  | "fileAccess"
  | "harnessAuth"
  | "harnessBroken"
  | "harnessAutoUpgradeFailed"
  | "harnessProbeFailed"
  | "harnessUpdatesAvailable"
  | "upgradeFailed"
  | "upgradeRunning"
  | "upgradeRequired"
  | "upgradeOutdated"
  | "upgradeManual"
  | "sessionsWaiting"

export type NodeActionCommand =
  | "confirmPairing"
  | "recheckFileAccess"
  | "refreshHarnesses"
  | "upgradeHarnesses"
  | "startUpgrade"
  | "switchUpgradeNow"
  | "openTab"

export type NodeActionItem = {
  kind: NodeActionKind
  tone: "bad" | "warn" | "info"
  tab: NodeTab
  command: NodeActionCommand
  /** Optional version / count / names used when rendering localized copy. */
  version?: string
  from?: string | null
  rolledBack?: boolean
  failureStep?: NodeUpgradeStep
  phase?: string
  running?: number
  drainingSince?: number | null
  switching?: boolean
  local?: boolean
  count?: number
  harnessId?: string
  reason?: HarnessDegradedReason
  names?: string[]
  locations?: string[]
  offlineReason?: string
  confinementReason?: string
  protocolOlder?: NodeProtocolOlder | null
  queuedCount?: number
  exclusiveBots?: number
}

export type NodeActionContext = {
  hubVersion?: string
  harnessReport?: RNodeHarnessReport | null
  harnessesError?: string
  harnessUpdates?: HarnessUpdates | null
  attentionCount?: number
  canConfirm?: boolean
  canUpgrade?: boolean
  canSwitchLocal?: boolean
  canUpgradeHarness?: boolean
  now?: number
}

const TONE_ORDER = { bad: 0, warn: 1, info: 2 } as const

/** Unified list of issues and active states on one Node.
 * Only problems impacting an in-use (managed) tool or blocked dispatch path carry `bad` / `warn`
 * (L0 attention), while compatible minor version lag or in-progress upgrades stay `info`. */
export function nodeActionItems(v: NodeView, ctx: NodeActionContext = {}): NodeActionItem[] {
  if (v.state === "revoked" || v.autoArchived) return []
  const hubVersion = v.hubVersion || ctx.hubVersion || ""
  const out: NodeActionItem[] = []
  const status = nodeStatus(v, hubVersion)
  const up = upgradeCard(v, hubVersion)
  const upgradeOnly = isUpgradeOnlyLink(v)

  if (status.kind === "pending") {
    out.push({
      kind: "pending",
      tone: "warn",
      tab: "settings",
      command: ctx.canConfirm ? "confirmPairing" : "openTab",
    })
  }

  // An offline Node blocks active work only when sessions are queued or an exclusive Bot relies on it.
  if (status.kind === "offline") {
    const queuedCount = v.queuedSessions ?? v.waiting ?? 0
    const exclusiveBots = v.exclusiveBotCount ?? 0
    if (queuedCount > 0 || exclusiveBots > 0) {
      out.push({
        kind: "offline",
        tone: "bad",
        tab: "settings",
        command: "openTab",
        offlineReason: offlineReason(v),
        queuedCount,
        exclusiveBots,
      })
    }
  }

  // Release upgrades: rolled back (bad) > upgrading (info/warn) > protocol upgrade-only (bad) > minor behind (info).
  if (up.kind === "failed") {
    out.push({
      kind: "upgradeFailed",
      tone: "bad",
      tab: "settings",
      command: ctx.canUpgrade && v.node?.upgrade?.can ? "startUpgrade" : "openTab",
      version: up.run.version,
      from: up.run.from_version ?? v.version ?? null,
      rolledBack: up.rolledBack,
      failureStep: up.run.failure?.step,
      phase: up.run.phase,
    })
  } else if (up.kind === "running") {
    const running = v.node?.running ?? v.running ?? 0
    const canSwitch = !!ctx.canUpgrade && ["staged", "draining"].includes(up.run.phase) && running > 0
    out.push({
      kind: "upgradeRunning",
      tone: "info",
      tab: "settings",
      command: canSwitch ? "switchUpgradeNow" : "openTab",
      version: up.run.version,
      from: up.run.from_version ?? null,
      phase: up.run.phase,
      running,
    })
  } else if (up.kind === "builtInUpdating") {
    const running = up.updating.running
    const switching = !!up.updating.switching
    const longWait = localDrainLongWait(up.updating, ctx.now)
    const canSwitch = !!ctx.canSwitchLocal && !switching && running > 0
    out.push({
      kind: "upgradeRunning",
      tone: longWait ? "warn" : "info",
      tab: "settings",
      command: canSwitch ? "switchUpgradeNow" : "openTab",
      version: up.to || undefined,
      from: up.from,
      phase: switching ? "switching" : "draining",
      running,
      drainingSince: up.updating.draining_since ?? null,
      switching,
      local: true,
    })
  } else if (upgradeOnly) {
    const protocolOlder = v.protocolOlder ?? v.node?.protocol_older ?? null
    const canRemoteUpgrade = !v.local && protocolOlder !== "hub" && !!ctx.canUpgrade && !!v.node?.upgrade?.can
    out.push({
      kind: "upgradeRequired",
      tone: "bad",
      tab: "settings",
      command: canRemoteUpgrade ? "startUpgrade" : "openTab",
      version: hubVersion || undefined,
      from: v.version ?? null,
      protocolOlder,
    })
  } else if (up.kind === "outdated") {
    out.push({
      kind: "upgradeOutdated",
      tone: "info",
      tab: "settings",
      command: ctx.canUpgrade ? "startUpgrade" : "openTab",
      version: up.to,
      from: up.from,
    })
  } else if (up.kind === "manual" && up.behind) {
    out.push({
      kind: "upgradeManual",
      tone: "info",
      tab: "settings",
      command: "openTab",
      version: up.to,
      from: up.from,
    })
  }

  // OS confinement & macOS Full Disk Access checks.
  const isMac = v.node?.host?.os === "macos" || (!v.node?.host && hostOf(v).kind === "mac")
  if (v.linked && v.node?.host?.confinement?.state === "unconfined") {
    out.push({
      kind: "unconfined",
      tone: "warn",
      tab: "settings",
      command: "openTab",
      confinementReason: v.node.host.confinement.reason,
    })
  }
  const fileAccess = v.linked && isMac && v.node?.host?.file_access?.status !== "not_applicable"
    ? v.node?.host?.file_access
    : undefined
  if (fileAccess?.status === "missing") {
    out.push({
      kind: "fileAccess",
      tone: "warn",
      tab: "settings",
      command: "recheckFileAccess",
      locations: fileAccess.locations.filter((l) => l.status === "missing").map((l) => l.location),
    })
  }

  // Managed ("in use") AI tools only: standby / unmanaged / disabled tools stay quiet.
  const report = ctx.harnessReport
  if (v.linked && v.state !== "pending" && !upgradeOnly && report?.state !== "upgrade_required") {
    const managedHarnesses = (report?.harnesses ?? []).filter(
      (h) => effectiveTakeover(h) === "managed",
    )
    const autoFailedMap = ctx.harnessUpdates?.auto_failed ?? {}

    for (const h of managedHarnesses) {
      if (h.degraded_reason === "authentication_required") {
        out.push({
          kind: "harnessAuth",
          tone: "warn",
          tab: "harness",
          command: "openTab",
          harnessId: h.id,
          names: [h.name],
          count: 1,
        })
      } else if (
        h.degraded_reason != null &&
        h.degraded_reason !== "installing"
      ) {
        out.push({
          kind: "harnessBroken",
          tone: "bad",
          tab: "harness",
          command: "openTab",
          harnessId: h.id,
          reason: h.degraded_reason,
          names: [h.name],
          count: 1,
        })
      } else if (h.available === false) {
        out.push({
          kind: "harnessBroken",
          tone: "bad",
          tab: "harness",
          command: "openTab",
          harnessId: h.id,
          reason: "session_unavailable",
          names: [h.name],
          count: 1,
        })
      }

      const failedComps = autoFailedMap[h.id]
      if (failedComps && Object.keys(failedComps).length > 0) {
        out.push({
          kind: "harnessAutoUpgradeFailed",
          tone: "bad",
          tab: "harness",
          command: "openTab",
          harnessId: h.id,
          names: [h.name],
          count: 1,
        })
      }
    }

    if (ctx.harnessesError || report?.state === "failed") {
      out.push({
        kind: "harnessProbeFailed",
        tone: "warn",
        tab: "harness",
        command: "refreshHarnesses",
        count: 1,
      })
    }

    const upgradableHarnesses = availableUpgradableHarnesses(ctx.harnessUpdates, report).filter(
      (u) => !effectiveAutoUpgrade(ctx.harnessUpdates?.auto_upgrade, u.harness) || !supportsAutoUpgrade(u),
    )
    if (upgradableHarnesses.length > 0) {
      out.push({
        kind: "harnessUpdatesAvailable",
        tone: "warn",
        tab: "harness",
        command: ctx.canUpgradeHarness && v.state === "active" ? "upgradeHarnesses" : "openTab",
        count: upgradableHarnesses.length,
        names: upgradableHarnesses.map((h) => h.name),
        running: upgradableHarnesses.reduce((n, h) => n + (h.active_sessions ?? 0), 0),
      })
    }
  }

  // Sessions waiting for user answers
  const asks = ctx.attentionCount ?? 0
  if (asks > 0) {
    out.push({
      kind: "sessionsWaiting",
      tone: "warn",
      tab: "overview",
      command: "openTab",
      count: asks,
    })
  }

  out.sort((a, b) => TONE_ORDER[a.tone] - TONE_ORDER[b.tone])
  return out
}

/** True when an action item warrants immediate L0 attention (including local Node drain/switch progress). */
export function isUrgentAttention(item: Pick<NodeActionItem, "tone" | "kind" | "local">): boolean {
  return item.tone === "bad" || item.tone === "warn" || (item.kind === "upgradeRunning" && !!item.local)
}

export type FleetAttentionItem = NodeActionItem & { node: NodeView }

/** Collect L0 attention items across every visible Node using identical rules as Node tabs. */
export function collectFleetAttentionItems(
  views: readonly NodeView[],
  opts: {
    hubVersion?: string
    harnesses?: Record<string, RNodeHarnessReport> | null
    harnessesError?: string
    harnessUpdatesByNode?: Record<string, HarnessUpdates | null | undefined>
    attentionByDevice?: Record<string, number>
    canConfirm?: boolean
    canUpgrade?: boolean
    canSwitchLocal?: boolean
    now?: number
  } = {},
): FleetAttentionItem[] {
  const out: FleetAttentionItem[] = []
  for (const v of views) {
    if (v.state === "revoked" || v.autoArchived) continue
    const items = nodeActionItems(v, {
      hubVersion: opts.hubVersion,
      harnessReport: opts.harnesses?.[v.id],
      harnessesError: opts.harnessesError,
      harnessUpdates: opts.harnessUpdatesByNode?.[v.id],
      attentionCount: v.device ? opts.attentionByDevice?.[v.device.id] ?? 0 : 0,
      canConfirm: opts.canConfirm,
      canUpgrade: opts.canUpgrade,
      canSwitchLocal: opts.canSwitchLocal,
      now: opts.now,
    })
    for (const item of items) {
      if (isUrgentAttention(item)) out.push({ ...item, node: v })
    }
  }
  out.sort((a, b) => TONE_ORDER[a.tone] - TONE_ORDER[b.tone])
  return out
}

export type TabBadge = { count?: number; tone?: "bad" | "warn" | "info" }

/** Counts and warning tones shown on the 3-tab Node bar; counts match the urgent items in `nodeActionItems`. */
export function nodeTabBadges(
  v: NodeView,
  actions: readonly NodeActionItem[],
  opts: { activeSessions?: number; harnessInUseCount?: number } = {},
): Record<NodeTab, TabBadge> {
  const badges: Record<NodeTab, TabBadge> = {
    overview: {},
    harness: {},
    settings: {},
  }
  const urgentByTab = (tab: NodeTab) => actions.filter((a) => a.tab === tab && isUrgentAttention(a))
  const byTabAll = (tab: NodeTab) => actions.filter((a) => a.tab === tab)
  const worst = (items: NodeActionItem[]): TabBadge["tone"] =>
    items.some((i) => i.tone === "bad") ? "bad" : items.some((i) => i.tone === "warn") ? "warn" : items.some((i) => i.tone === "info") ? "info" : undefined

  const hUrgent = urgentByTab("harness")
  if (hUrgent.length > 0) {
    badges.harness = {
      count: hUrgent.reduce((n, i) => n + (i.count ?? 1), 0),
      tone: worst(hUrgent),
    }
  } else if (opts.harnessInUseCount) {
    badges.harness = { count: opts.harnessInUseCount }
  }

  const oUrgent = urgentByTab("overview")
  const active = opts.activeSessions ?? (v.running ?? 0)
  if (oUrgent.length > 0) {
    badges.overview = {
      count: oUrgent.reduce((n, i) => n + (i.count ?? 1), 0),
      tone: worst(oUrgent),
    }
  } else if (active > 0) {
    badges.overview = { count: active }
  }

  const sUrgent = urgentByTab("settings")
  const sAll = byTabAll("settings")
  if (sUrgent.length > 0) {
    badges.settings = { count: sUrgent.length, tone: worst(sUrgent) }
  } else if (sAll.length > 0 && sAll.some((i) => i.kind === "upgradeRunning")) {
    badges.settings = { count: 1, tone: "info" }
  }

  return badges
}

/** Sanitized, read-only diagnostic snapshot safe to copy/share: never includes keys, secrets or tokens. */
export function nodeDiagnosticSnapshot(
  v: NodeView,
  opts: {
    hubVersion?: string
    vitals?: RVitals | null
    harnessReport?: RNodeHarnessReport | null
    harnessesError?: string
    now?: number
  } = {},
) {
  const hubVersion = opts.hubVersion ?? ""
  const vit = opts.vitals ?? null
  const hr = opts.harnessReport ?? null
  const status = nodeStatus(v, hubVersion)
  const host = hostOf(v, vit?.latest)
  return {
    captured_at: new Date(opts.now ?? Date.now()).toISOString(),
    node: {
      id: v.id,
      name: v.name,
      local: v.local,
      state: v.state,
      linked: v.linked,
      link_mode: v.linkMode ?? v.node?.link_mode ?? "normal",
      protocol: v.node?.protocol ?? null,
      protocol_older: v.protocolOlder ?? v.node?.protocol_older ?? null,
      paused: v.paused,
      status: status.kind,
      version: v.version ?? null,
      hub_version: v.hubVersion || hubVersion || null,
      fingerprint: v.fingerprint ?? null,
      last_seen: v.lastSeen ?? null,
      sessions: { running: v.running ?? null, waiting: v.waiting ?? null, max: v.max ?? null },
      sessions_30d: v.sessions30d ?? 0,
      queued_sessions: v.queuedSessions ?? 0,
    },
    link: {
      route: linkRoute(v),
      via: v.node?.link?.via ?? null,
      tls: v.node?.link?.tls ?? null,
      peer: v.node?.link?.peer ?? null,
      since: v.node?.link?.since ?? null,
      latency_ms: v.node?.link?.latency_ms ?? null,
      offline: v.node?.offline ?? null,
      link_error: v.linkError ?? null,
    },
    host: {
      os: host.os,
      arch: host.arch,
      cpus: host.cpus,
      mem_gb: host.memGb,
      hostname: host.hostname,
      file_access: v.node?.host?.file_access ?? null,
      confinement: v.node?.host?.confinement ?? null,
    },
    upgrade: v.node?.upgrade
      ? {
          build: v.node.upgrade.stale ? null : (v.node.upgrade.build ?? null),
          policy: v.node.upgrade.policy,
          own_policy: v.node.upgrade.own_policy ?? null,
          can: v.node.upgrade.can,
          reason: v.node.upgrade.reason,
          latest: v.node.upgrade.latest ?? null,
        }
      : null,
    removal: v.node?.removal
      ? {
          reason: v.node.removal.reason,
          latest: v.node.removal.latest ?? null,
        }
      : null,
    vitals: vit
      ? {
          sampling: vit.sampling,
          latest: vit.latest,
          tokens: vit.tokens,
          gaps_count: vit.gaps?.length ?? 0,
          series_points: vit.series?.length ?? 0,
        }
      : null,
    harnesses: hr
      ? {
          state: hr.state,
          checked_at: hr.checked_at,
          stale: hr.stale,
          error: opts.harnessesError || hr.error,
          items: hr.harnesses.map((h) => ({
            id: h.id,
            name: h.name,
            takeover: effectiveTakeover(h),
            state: harnessState(h),
            available: h.available,
            version: h.version || null,
            adapter_version: h.adapter_version,
            degraded_reason: h.degraded_reason,
            default_model: h.default_model ?? null,
            models_count: h.models.length,
            error: h.error,
          })),
        }
      : opts.harnessesError
        ? { error: opts.harnessesError }
        : null,
  }
}
