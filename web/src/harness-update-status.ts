/** Shared, pure harness maintenance states, reason-code mapping, and unified Harness card merge.
 * Acceptance and a network timeout never mean success. */
import type { RNodeHarness, RNodeHarnessReport } from "./api.ts"
import type { ComponentInstallSource } from "./gen/ComponentInstallSource.ts"
import type { ComponentUpdateReason } from "./gen/ComponentUpdateReason.ts"
import type { ComponentUpdateState } from "./gen/ComponentUpdateState.ts"
import type { HarnessAutoUpgradeMode } from "./gen/HarnessAutoUpgradeMode.ts"
import type { HarnessAutoUpgradePolicy } from "./gen/HarnessAutoUpgradePolicy.ts"
import type { HarnessComponentUpdateView } from "./gen/HarnessComponentUpdateView.ts"
import type { HarnessServingBot } from "./gen/HarnessServingBot.ts"
import type { HarnessTakeoverState } from "./gen/HarnessTakeoverState.ts"
import type { HarnessUpdateReportView } from "./gen/HarnessUpdateReportView.ts"
import type { HarnessUpdatesResponse } from "./gen/HarnessUpdatesResponse.ts"
import type { HarnessUpdateView } from "./gen/HarnessUpdateView.ts"
import type { HarnessUpgradeBlockReason } from "./gen/HarnessUpgradeBlockReason.ts"
import type { HarnessUpgradeReceipt } from "./gen/HarnessUpgradeReceipt.ts"
import type { SetHarnessAutoUpgrade } from "./gen/SetHarnessAutoUpgrade.ts"
import type { UpgradeHarnessResponse } from "./gen/UpgradeHarnessResponse.ts"
import type { UpgradeMethod } from "./gen/UpgradeMethod.ts"

export type {
  ComponentInstallSource,
  ComponentUpdateReason,
  ComponentUpdateState,
  HarnessAutoUpgradeMode,
  HarnessAutoUpgradePolicy,
  HarnessComponentUpdateView as ComponentUpdate,
  HarnessServingBot,
  HarnessTakeoverState,
  HarnessUpdateReportView,
  HarnessUpdatesResponse as HarnessUpdates,
  HarnessUpdateView as HarnessUpdate,
  HarnessUpgradeBlockReason,
  HarnessUpgradeReceipt as HarnessReceipt,
  SetHarnessAutoUpgrade,
  UpgradeHarnessResponse,
  UpgradeMethod,
}

export type ReceiptStatus = "waiting" | "running" | "unknown" | "succeeded" | "failed" | null

/** Succeeded upgrade receipts retire automatically after 2 minutes so resolved cards go quiet. */
export const UPGRADE_RECEIPT_TTL_MS = 120_000

/** Deterministic takeover fallback for tests/fixtures that omit backend-computed `takeover`. */
export function effectiveTakeover(
  h: Pick<RNodeHarness, "available"> &
    Partial<Pick<RNodeHarness, "takeover" | "serving_bots" | "sessions_30d" | "override_state">>,
): HarnessTakeoverState {
  if (h.takeover) return h.takeover
  if (h.override_state === "disabled") return "disabled"
  if (h.override_state === "enabled") return "managed"
  if ((h.serving_bots?.length ?? 0) > 0 || (h.sessions_30d ?? 0) > 0) return "managed"
  return h.available === true ? "standby" : "unmanaged"
}

/** Components with a checked newer version that this Node can upgrade via an official method. */
export function updateTargets(h: Pick<HarnessUpdateView, "components">): Record<string, string> {
  return Object.fromEntries(
    h.components
      .filter((c) => c.can_upgrade && c.state === "available" && c.latest)
      .map((c) => [c.id, c.latest!]),
  )
}

/** Components whose official updater checks and upgrades in one command (manual trigger only). */
export function selfUpdateTargets(h: Pick<HarnessUpdateView, "components">): string[] {
  return h.components
    .filter((c) => c.can_upgrade && c.state === "check_on_upgrade")
    .map((c) => c.id)
}

/** Whether the harness currently has a checked newer version ready for one-click upgrade.
 * Never returns true solely because a component is `check_on_upgrade`, preventing sticky
 * "Check & upgrade" buttons next to already-completed receipts. */
export function hasUpgradeAction(h: Pick<HarnessUpdateView, "can_upgrade" | "components">): boolean {
  if (!h.can_upgrade) return false
  return Object.keys(updateTargets(h)).length > 0
}

/** Components whose installed version fails their declared or probed minimum requirement. */
export function unmetRequirementComponents(
  h: Pick<HarnessUpdateView, "components"> | null | undefined,
): HarnessComponentUpdateView[] {
  if (!h) return []
  return h.components.filter((c) => c.requirement_met === false)
}

/** True when the harness reports any component below its required minimum version. */
export function hasUnmetRequirement(
  h: Pick<HarnessUpdateView, "requirement_met" | "components"> | null | undefined,
): boolean {
  if (!h) return false
  return h.requirement_met === false || unmetRequirementComponents(h).length > 0
}

export function receiptStatus(r?: HarnessUpgradeReceipt | null): ReceiptStatus {
  if (!r) return null
  if (r.state.state === "finished") return r.state.outcome === "succeeded" ? "succeeded" : "failed"
  if (r.state.state === "unknown") return "unknown"
  if (r.state.state === "waiting") return "waiting"
  return "running"
}

/** Whether an upgrade receipt should still be rendered alongside a harness card.
 * Settled `"succeeded"` receipts retire after `UPGRADE_RECEIPT_TTL_MS` and never appear
 * alongside an active upgrade CTA. */
export function isReceiptVisible(
  r: HarnessUpgradeReceipt | null | undefined,
  hasAction: boolean,
  observedAtMs?: number | null,
  nowMs: number = Date.now(),
): boolean {
  const st = receiptStatus(r)
  if (!st) return false
  if (st === "succeeded") {
    if (hasAction) return false
    if (observedAtMs != null && nowMs - observedAtMs >= UPGRADE_RECEIPT_TTL_MS) return false
  }
  return true
}

/** Effective automatic upgrade setting for one harness (per-harness override > Node default, default on). */
export function effectiveAutoUpgrade(
  policy: HarnessAutoUpgradePolicy | null | undefined,
  harness: string,
): boolean {
  if (!policy) return true
  if (Object.prototype.hasOwnProperty.call(policy.harnesses, harness)) return !!policy.harnesses[harness]
  return !!policy.enabled
}

/** True when this harness explicitly overrides the Node-level auto-upgrade switch. */
export function isAutoUpgradeOverridden(
  policy: HarnessAutoUpgradePolicy | null | undefined,
  harness: string,
): boolean {
  return !!policy && Object.prototype.hasOwnProperty.call(policy.harnesses, harness)
}

/** Auto-upgrade requires at least one upgradable component whose version can be checked before running. */
export function supportsAutoUpgrade(h: Pick<HarnessUpdateView, "components">): boolean {
  return h.components.some(
    (c) =>
      c.can_upgrade &&
      c.state !== "check_on_upgrade" &&
      c.state !== "not_installed" &&
      c.state !== "unsupported",
  )
}

/** Harnesses with a known newer version eligible for user upgrade action right now.
 * When `probeReport` is supplied, restricts suggestions to available, active ("managed") tools
 * so broken or unused tools never receive one-click upgrade prompts. */
export function availableUpgradableHarnesses(
  data?: HarnessUpdatesResponse | null,
  probeReport?: Pick<RNodeHarnessReport, "harnesses"> | null,
): HarnessUpdateView[] {
  if (!data?.report || data.error) return []
  const probeById = probeReport ? new Map(probeReport.harnesses.map((p) => [p.id, p])) : null
  return data.report.harnesses.filter((h) => {
    if (!hasUpgradeAction(h)) return false
    if (probeById) {
      const probe = probeById.get(h.harness)
      if (!probe || probe.available !== true || effectiveTakeover(probe) !== "managed") return false
    }
    const st = receiptStatus(data.runs?.[h.harness] ?? h.operation)
    return st !== "running" && st !== "waiting" && st !== "unknown"
  })
}

/** Map a strongly-typed component update reason to its i18n key and interpolation parameters. */
export function componentReasonI18n(
  reason: ComponentUpdateReason,
): { key: string; params?: Record<string, string> } {
  switch (reason.code) {
    case "package_manager_unsupported":
      return { key: "devices:harnessUpdates.componentReason.package_manager_unsupported", params: { manager: reason.manager } }
    case "tool_missing":
      return { key: "devices:harnessUpdates.componentReason.tool_missing", params: { tool: reason.tool } }
    case "not_installed":
    case "custom_manifest":
    case "symlink_escape":
    case "read_only_path":
    case "homebrew_unverified":
    case "unverified_upgrader":
    case "custom_install_path":
    case "node_runtime_incompatible":
    case "npm_registry_failed":
    case "brew_info_failed":
    case "brew_version_missing":
      return { key: `devices:harnessUpdates.componentReason.${reason.code}` }
  }
}

export type MergedNodeHarness = {
  id: string
  name: string
  probe: RNodeHarness | null
  update: HarnessUpdateView | null
  receipt: HarnessUpgradeReceipt | null
  autoFailed: Record<string, string> | null
}

/** Combine probe observations and component update inventory into one unified list per harness. */
export function mergeNodeHarnesses(
  probeReport?: RNodeHarnessReport | null,
  updates?: HarnessUpdatesResponse | null,
): MergedNodeHarness[] {
  const probeList = probeReport?.harnesses ?? []
  const updateList = updates?.report?.harnesses ?? []
  const runs = updates?.runs ?? {}
  const autoFailedMap = updates?.auto_failed ?? {}
  const updateById = new Map(updateList.map((u) => [u.harness, u]))
  const seen = new Set<string>()
  const all: MergedNodeHarness[] = []

  const autoErr = (id: string): Record<string, string> | null => {
    const raw = autoFailedMap[id]
    return raw && Object.keys(raw).length > 0 ? raw : null
  }

  for (const probe of probeList) {
    seen.add(probe.id)
    const update = updateById.get(probe.id) ?? null
    all.push({
      id: probe.id,
      name: probe.name || update?.name || probe.id,
      probe,
      update,
      receipt: runs[probe.id] ?? update?.operation ?? null,
      autoFailed: autoErr(probe.id),
    })
  }
  for (const update of updateList) {
    if (seen.has(update.harness)) continue
    seen.add(update.harness)
    all.push({
      id: update.harness,
      name: update.name || update.harness,
      probe: null,
      update,
      receipt: runs[update.harness] ?? update?.operation ?? null,
      autoFailed: autoErr(update.harness),
    })
  }
  for (const [id, receipt] of Object.entries(runs)) {
    if (seen.has(id)) continue
    seen.add(id)
    all.push({ id, name: id, probe: null, update: null, receipt, autoFailed: autoErr(id) })
  }

  return all
}
