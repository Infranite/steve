import type { RNodeHarness, RNodeHarnessReport } from "./api.ts"
import { isUpgradeOnlyLink, type NodeView } from "./device-model.ts"
import type { DefaultModelSource } from "./gen/DefaultModelSource.ts"
import type { HarnessDegradedReason } from "./gen/HarnessDegradedReason.ts"
import type { HarnessServingBot } from "./gen/HarnessServingBot.ts"
import type { HarnessTakeoverState } from "./gen/HarnessTakeoverState.ts"
import { effectiveTakeover, hasUpgradeAction, type MergedNodeHarness } from "./harness-update-status.ts"
import { t } from "./i18n/index.ts"

export { effectiveTakeover }

export type HarnessDisplayState =
  | "ready"
  | "authentication_required"
  | "unknown"
  | "not_installed"
  | "installing"
  | "unavailable"
  | "disabled"

/** User-facing tool sections on a Node page (plain words: 在用 / 可用 / 已收起). */
export type HarnessSection = "in_use" | "available" | "collapsed"

export type HarnessAttentionAction =
  | "login_device_flow"
  | "copy_login_command"
  | "copy_refresh_env"
  | "upgrade"
  | "install"
  | "retry_install"
  | "copy_adapter_install"
  | "refresh"

export type PartitionedNodeHarnesses = {
  inUse: MergedNodeHarness[]
  available: MergedNodeHarness[]
  collapsed: MergedNodeHarness[]
}

const REASON_SEVERITY: Record<HarnessDegradedReason, number> = {
  authentication_required: 0,
  adapter_package_missing: 1,
  command_not_in_service_path: 2,
  initialize_failed: 3,
  version_outdated: 4,
  runtime_incompatible: 5,
  adapter_missing: 6,
  install_failed: 7,
  session_unavailable: 8,
  installing: 9,
  probe_unknown: 10,
}

export function harnessState(h: RNodeHarness): HarnessDisplayState {
  if (effectiveTakeover(h) === "disabled") return "disabled"
  if (h.degraded_reason === "authentication_required") return "authentication_required"
  if (h.available) return "ready"
  if (h.degraded_reason === "installing" || h.setup?.state === "installing") return "installing"
  if (h.available == null) return "unknown"
  if (h.installed === false || (h.setup?.state === "not_installed" && !h.degraded_reason)) return "not_installed"
  return "unavailable"
}

/** Whether a merged harness entry has any installed, partially installed, or configured presence. */
export function isHarnessInstalled(item: MergedNodeHarness): boolean {
  const { probe, update, receipt } = item
  if (probe?.available === true) return true
  if (receipt != null) return true
  if (update?.components.some((c) => c.state !== "not_installed" || !!c.installed)) return true
  if (!probe) return false
  if (probe.installed === true) return true
  if (
    probe.missing_command?.kind === "command_not_in_service_path" ||
    probe.missing_command?.kind === "adapter_package_missing"
  ) return true
  if (probe.degraded_reason != null) return true
  if (probe.available == null) return true
  if (probe.setup) {
    if (probe.setup.state !== "not_installed") return true
    if (probe.setup.error || probe.version) return true
    if (probe.setup.components.some((c) => c.status === "installed" || !!c.detected)) return true
    return false
  }
  return probe.installed !== false && !!probe.version
}

/** Classify a merged harness into 在用 (`in_use`), 可用 (`available`), or 已收起 (`collapsed`). */
export function harnessSection(item: MergedNodeHarness): HarnessSection {
  const { probe } = item
  if (!probe) return isHarnessInstalled(item) ? "available" : "collapsed"
  const takeover = effectiveTakeover(probe)
  if (takeover === "managed") return "in_use"
  if (takeover === "standby") {
    return probe.available === true && probe.degraded_reason == null ? "available" : "collapsed"
  }
  return "collapsed"
}

/** Resolve the single strongly-typed reason explaining why a harness cannot serve right now. */
export function effectiveDegradedReason(item: MergedNodeHarness): HarnessDegradedReason | null {
  const { probe } = item
  if (!probe) return null
  if (effectiveTakeover(probe) === "disabled") return null
  if (probe.available === true && probe.degraded_reason == null) return null
  if (probe.degraded_reason) return probe.degraded_reason
  if (probe.setup?.state === "installing") return "installing"
  if (probe.setup?.state === "unavailable") {
    return probe.setup.error ? "install_failed" : "runtime_incompatible"
  }
  if (probe.setup?.state === "not_installed") {
    return isHarnessInstalled(item) ? "adapter_missing" : null
  }
  if (probe.available == null) return "probe_unknown"
  if (probe.installed !== false && !probe.available) return "session_unavailable"
  return null
}

/** True when an active ("in_use" / managed) tool is broken or failed an automatic upgrade. */
export function isManagedAttention(item: MergedNodeHarness): boolean {
  if (!item.probe) return false
  if (effectiveTakeover(item.probe) !== "managed") return false
  return effectiveDegradedReason(item) != null || (item.autoFailed != null && Object.keys(item.autoFailed).length > 0)
}

/** Operator CLI command to install a missing ACP adapter on the target Node host. */
export function adapterInstallCliCommand(item: MergedNodeHarness, local: boolean): string | null {
  const probe = item.probe
  if (!probe) return null
  if (probe.missing_command?.adapter_package || (probe.setup?.components.length ?? 0) > 0) {
    return `steve adapters install ${item.id} ${local ? "hub" : "node"}`
  }
  return formatInstallCommand(probe.install_hint)
}

export type AuthRecoveryMeta = {
  osKind: "macos" | "linux" | "windows" | "other"
  supportsDeviceFlow: boolean
  manualCommand: string | null
  keychainApplies: boolean
}

/** OS-aware authentication recovery metadata (never advises macOS Keychain on Linux/Windows). */
export function authRecoveryMeta(
  item: Pick<MergedNodeHarness, "probe">,
  nodeOs?: string | null,
  execAllowed = true,
): AuthRecoveryMeta {
  const raw = (nodeOs ?? "").toLowerCase()
  const osKind: AuthRecoveryMeta["osKind"] = /mac|darwin/.test(raw)
    ? "macos"
    : /linux|ubuntu|debian|fedora|centos|alpine|arch/.test(raw)
      ? "linux"
      : /win/.test(raw)
        ? "windows"
        : "other"
  return {
    osKind,
    supportsDeviceFlow: !!execAllowed && !!item.probe?.device_flow_supported,
    manualCommand: item.probe?.manual_login_command?.trim() || null,
    keychainApplies: osKind === "macos",
  }
}

/** Choose the primary action for a degraded harness card, prioritizing one-step recovery. */
export function attentionActionFor(
  item: MergedNodeHarness,
  reason: HarnessDegradedReason,
  opts: { canInstall?: boolean; canInstallLocal?: boolean; canUpgrade: boolean; canExec?: boolean; hasAdapterInstallCommand?: boolean },
): HarnessAttentionAction {
  const canInstall = opts.canInstall ?? opts.canInstallLocal ?? false
  const upgradeReady = opts.canUpgrade && !!item.update && hasUpgradeAction(item.update)
  if (reason === "authentication_required") {
    if (opts.canExec !== false && item.probe?.device_flow_supported) return "login_device_flow"
    if (item.probe?.manual_login_command?.trim()) return "copy_login_command"
    return "refresh"
  }
  if (reason === "command_not_in_service_path" && item.probe?.missing_command?.refresh_command) {
    return "copy_refresh_env"
  }
  if (reason === "adapter_package_missing") {
    if (canInstall) return "install"
    if (opts.hasAdapterInstallCommand) return "copy_adapter_install"
    return "refresh"
  }
  if (reason === "install_failed") {
    return canInstall ? "retry_install" : "refresh"
  }
  if (reason === "version_outdated") {
    if (upgradeReady) return "upgrade"
    return canInstall ? "install" : "refresh"
  }
  if (reason === "adapter_missing") {
    if (canInstall) return "install"
    if (upgradeReady) return "upgrade"
    return "refresh"
  }
  if (reason === "initialize_failed" && upgradeReady) {
    return "upgrade"
  }
  return "refresh"
}

/** Turn a harness `install_hint` (package name or shell snippet) into a copyable terminal command. */
export function formatInstallCommand(hint?: string | null): string | null {
  const trimmed = hint?.trim()
  if (!trimmed) return null
  if (/\s/.test(trimmed)) return trimmed
  return `npm install -g ${trimmed}`
}

function compareByName(a: MergedNodeHarness, b: MergedNodeHarness): number {
  const nameOrder = a.name.localeCompare(b.name, "en", { sensitivity: "base" })
  if (nameOrder !== 0) return nameOrder
  return a.id.localeCompare(b.id)
}

/** Partition merged harnesses into 在用 (`inUse`), 可用 (`available`), and 已收起 (`collapsed`). */
export function partitionNodeHarnesses(items: readonly MergedNodeHarness[]): PartitionedNodeHarnesses {
  const inUse: MergedNodeHarness[] = []
  const available: MergedNodeHarness[] = []
  const collapsed: MergedNodeHarness[] = []

  for (const item of items) {
    const sec = harnessSection(item)
    if (sec === "in_use") inUse.push(item)
    else if (sec === "available") available.push(item)
    else collapsed.push(item)
  }

  inUse.sort((a, b) => {
    const ra = effectiveDegradedReason(a)
    const rb = effectiveDegradedReason(b)
    const sa = ra ? REASON_SEVERITY[ra] : 99
    const sb = rb ? REASON_SEVERITY[rb] : 99
    if (sa !== sb) return sa - sb
    return compareByName(a, b)
  })
  available.sort(compareByName)
  collapsed.sort((a, b) => {
    const da = effectiveTakeover(a.probe ?? { available: false }) === "disabled" ? 0 : effectiveDegradedReason(a) ? 1 : a.probe?.setup?.can_install ? 2 : 3
    const db = effectiveTakeover(b.probe ?? { available: false }) === "disabled" ? 0 : effectiveDegradedReason(b) ? 1 : b.probe?.setup?.can_install ? 2 : 3
    if (da !== db) return da - db
    return compareByName(a, b)
  })

  return { inUse, available, collapsed }
}

/** Concise one-line AI tool summary shown on line 2 of each machine card (plain copy only). */
export function harnessSummary(
  v: Pick<NodeView, "linked" | "linkMode" | "node" | "version" | "hubVersion" | "protocolOlder">,
  r?: RNodeHarnessReport | null,
  hubVersion = "",
): string {
  if (!v.linked || r?.state === "offline") return t(r?.checked_at ? "devices:harness.offlineCached" : "devices:harness.offline")
  if (isUpgradeOnlyLink(v) || r?.state === "upgrade_required") {
    const older = v.protocolOlder ?? v.node?.protocol_older ?? null
    const from = v.version || ""
    const to = v.hubVersion || hubVersion || ""
    if (older === "hub") return t("devices:harness.upgradeRequiredHub", { from: from || "?", to: to || "?" })
    return from && to
      ? t("devices:harness.upgradeRequired", { from, to })
      : t("devices:harness.upgradeRequiredUnknown")
  }
  if (!r || r.state === "unreported") return t("devices:harness.unreported")
  if (r.state === "unsupported") return t("devices:harness.unsupported")
  if (r.state === "failed") return t(r.checked_at ? "devices:harness.failedCached" : "devices:harness.failed")

  const inUse = r.harnesses.filter((h) => effectiveTakeover(h) === "managed")
  const ready = r.harnesses.filter((h) => h.available === true)
  const text = inUse.length > 0
    ? t("devices:harness.inUseNames", {
        names: inUse.map((h) => h.name).join(" · "),
      })
    : ready.length > 0
      ? t("devices:harness.readyCount", { count: ready.length })
      : t(r.harnesses.some((h) => h.available == null) ? "devices:harness.unprobed" : "devices:harness.none")
  return r.stale ? `${t("devices:harness.stale")} · ${text}` : text
}

export type ToolNodePresence = {
  nodeId: string
  nodeName: string
  local: boolean
  linked: boolean
  os: string | null
  takeover: HarnessTakeoverState
  available: boolean | null
  installed: boolean
  version: string
  defaultModel?: string
  defaultModelSource?: DefaultModelSource
  degradedReason: HarnessDegradedReason | null
  manualLoginCommand?: string
  deviceFlowSupported: boolean
  execAllowed: boolean
  servingBots: HarnessServingBot[]
  sessions30d: number
}

export type AggregatedToolView = {
  id: string
  name: string
  section: HarnessSection
  readyNodes: number
  totalInstalledNodes: number
  totalNodes: number
  sessions30d: number
  servingBots: Array<HarnessServingBot & { nodeIds: string[] }>
  perNode: ToolNodePresence[]
  /** True when >=2 online ready nodes have different default models and a Bot follows default. */
  hasDefaultDrift: boolean
  hasDegradedInUse: boolean
}

const SECTION_RANK: Record<HarnessSection, number> = { in_use: 0, available: 1, collapsed: 2 }

/** Aggregate harness inventory across live Nodes for the "By Tool" (按工具) perspective. */
export function aggregateToolsAcrossNodes(
  views: readonly NodeView[],
  harnessesByNode: Record<string, RNodeHarnessReport> | null | undefined,
): AggregatedToolView[] {
  const liveNodes = views.filter((v) => v.state !== "revoked" && !v.autoArchived)
  const byId = new Map<string, {
    id: string
    name: string
    perNode: ToolNodePresence[]
    botMap: Map<string, HarnessServingBot & { nodeIds: string[] }>
  }>()

  for (const v of liveNodes) {
    const report = harnessesByNode?.[v.id]
    if (!report) continue
    const execAllowed = v.local ? true : report.exec_allowed !== false
    for (const h of report.harnesses) {
      let bucket = byId.get(h.id)
      if (!bucket) {
        bucket = { id: h.id, name: h.name || h.id, perNode: [], botMap: new Map() }
        byId.set(h.id, bucket)
      }
      const takeover = effectiveTakeover(h)
      const bots = h.serving_bots ?? []
      for (const bot of bots) {
        const prev = bucket.botMap.get(bot.bot_id)
        if (prev) {
          if (!prev.nodeIds.includes(v.id)) prev.nodeIds.push(v.id)
          if (!prev.model && bot.model) prev.model = bot.model
          prev.follows_default = prev.follows_default || bot.follows_default
        } else {
          bucket.botMap.set(bot.bot_id, { ...bot, nodeIds: [v.id] })
        }
      }
      bucket.perNode.push({
        nodeId: v.id,
        nodeName: v.name,
        local: v.local,
        linked: v.linked,
        os: v.node?.host?.os ?? null,
        takeover,
        available: h.available,
        installed: h.installed,
        version: h.version,
        defaultModel: h.default_model,
        defaultModelSource: h.default_model_source,
        degradedReason: h.degraded_reason,
        manualLoginCommand: h.manual_login_command,
        deviceFlowSupported: h.device_flow_supported,
        execAllowed,
        servingBots: bots,
        sessions30d: h.sessions_30d ?? 0,
      })
    }
  }

  const out: AggregatedToolView[] = []
  for (const bucket of byId.values()) {
    const section: HarnessSection = bucket.perNode.some((n) => n.takeover === "managed")
      ? "in_use"
      : bucket.perNode.some((n) => n.takeover === "standby" && n.available === true && !n.degradedReason)
        ? "available"
        : "collapsed"
    const readyNodes = bucket.perNode.filter((n) => n.linked && n.available === true && n.takeover !== "disabled").length
    const totalInstalledNodes = bucket.perNode.filter((n) => n.installed || n.available === true).length
    const sessions30d = bucket.perNode.reduce((acc, n) => acc + n.sessions30d, 0)
    const servingBots = [...bucket.botMap.values()]
    const distinctModels = new Set(
      bucket.perNode
        .filter((n) => n.linked && n.available === true && n.defaultModel)
        .map((n) => n.defaultModel!),
    )
    const hasDefaultDrift = distinctModels.size >= 2 && servingBots.some((b) => b.follows_default)
    const hasDegradedInUse = bucket.perNode.some(
      (n) => n.takeover === "managed" && (n.degradedReason != null || n.available === false),
    )

    out.push({
      id: bucket.id,
      name: bucket.name,
      section,
      readyNodes,
      totalInstalledNodes,
      totalNodes: bucket.perNode.length,
      sessions30d,
      servingBots,
      perNode: bucket.perNode,
      hasDefaultDrift,
      hasDegradedInUse,
    })
  }

  out.sort((a, b) => {
    const sr = SECTION_RANK[a.section] - SECTION_RANK[b.section]
    if (sr !== 0) return sr
    if (a.hasDegradedInUse !== b.hasDegradedInUse) return a.hasDegradedInUse ? -1 : 1
    if (a.hasDefaultDrift !== b.hasDefaultDrift) return a.hasDefaultDrift ? -1 : 1
    return a.name.localeCompare(b.name, "en", { sensitivity: "base" })
  })
  return out
}
