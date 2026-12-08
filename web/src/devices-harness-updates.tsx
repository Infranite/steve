import { useCallback, useEffect, useRef, useState } from "react"
import { ChevronRightIcon, DownloadIcon, LockIcon } from "lucide-react"
import { api } from "@/api"
import { Badge } from "@/components/affect/badge-clean"
import { Switch } from "@/components/affect/switch-clean"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { useDevices } from "@/devices-data"
import { useT } from "@/i18n"
import type { NodeTab } from "@/node-detail-model"
import { st, useStore } from "@/store"
import {
  availableUpgradableHarnesses,
  componentReasonI18n,
  effectiveAutoUpgrade,
  hasUnmetRequirement,
  hasUpgradeAction,
  isAutoUpgradeOverridden,
  isReceiptVisible,
  receiptStatus,
  selfUpdateTargets,
  supportsAutoUpgrade,
  unmetRequirementComponents,
  UPGRADE_RECEIPT_TTL_MS,
  updateTargets,
  type HarnessAutoUpgradeMode,
  type HarnessAutoUpgradePolicy,
  type HarnessReceipt,
  type HarnessUpdate,
  type HarnessUpdates,
} from "@/harness-update-status"
import { isUpgradeOnlyLink, type NodeView } from "@/device-model"

/** Cache by Node id only; receipts, installed versions, and auto-upgrade policy belong to that Node. */
const cache = new Map<string, HarnessUpdates>()

export const DEFAULT_AUTO_POLICY: HarnessAutoUpgradePolicy = { enabled: true, harnesses: {} }

/** Shared state and actions for Node harness updates, used by AI Tools tab and Overview attention. */
export function useNodeHarnessUpdates(v: NodeView) {
  useStore()
  const t = useT(), { refreshHarnesses, harnesses, reloadMaintenanceLog } = useDevices()
  const [data, setData] = useState<HarnessUpdates | null>(() => cache.get(v.id) ?? null)
  const [busy, setBusy] = useState(false), [error, setError] = useState("")
  const [message, setMessage] = useState("")
  const [requesting, setRequesting] = useState<string | null>(null)
  const [savingAuto, setSavingAuto] = useState<string | null>(null)
  const [finishedAt, setFinishedAt] = useState<Record<string, number>>({})
  const [, setNowTick] = useState(() => Date.now())
  const reading = useRef(false), sending = useRef(false), mounted = useRef(true)
  const seeded = useRef(false), seenSucceeded = useRef<Set<string>>(new Set())

  const upgradeOnly = isUpgradeOnlyLink(v)
  const probeReport = harnesses?.[v.id]

  const reload = useCallback(async (fresh = false) => {
    if (reading.current || upgradeOnly) return
    reading.current = true
    setBusy(true)
    try {
      const result = await api.harnessUpdates(v.id, fresh)
      if (result.report && result.report.node !== v.id) throw new Error(t("devices:harnessUpdates.wrongNode"))
      cache.set(v.id, result)
      let newlySucceeded = false
      const newlyFinishedAt: Record<string, number> = {}
      const now = Date.now()
      for (const [harnessId, receipt] of Object.entries(result.runs ?? {})) {
        if (receiptStatus(receipt) === "succeeded" && !seenSucceeded.current.has(receipt.operation)) {
          seenSucceeded.current.add(receipt.operation)
          newlyFinishedAt[harnessId] = now
          if (seeded.current) newlySucceeded = true
        }
      }
      seeded.current = true
      if (mounted.current) {
        if (Object.keys(newlyFinishedAt).length > 0) {
          setFinishedAt((prev) => ({ ...newlyFinishedAt, ...prev }))
        }
        setData(result)
        setError("")
      }
      if (newlySucceeded) {
        void refreshHarnesses(v.id)
        reloadMaintenanceLog()
      }
    } catch (e) {
      if (mounted.current) setError((e as Error).message)
    } finally {
      reading.current = false
      if (mounted.current) setBusy(false)
    }
  }, [v.id, t, refreshHarnesses, reloadMaintenanceLog, upgradeOnly])

  useEffect(() => {
    mounted.current = true
    seeded.current = false
    seenSucceeded.current = new Set()
    setData(cache.get(v.id) ?? null)
    setFinishedAt({})
    if (st.owner && v.state !== "revoked" && !upgradeOnly) void reload()
    return () => { mounted.current = false }
  }, [reload, v.id, v.state, st.owner, upgradeOnly])

  const active =
    !!data?.report?.checking ||
    Object.values(data?.runs ?? {}).some((r) => ["running", "waiting", "unknown"].includes(receiptStatus(r) ?? ""))

  useEffect(() => {
    if (!st.owner || v.state === "revoked" || upgradeOnly) return
    const timer = setInterval(() => { if (!document.hidden) void reload() }, active ? 1500 : 10_000)
    const visible = () => { if (!document.hidden) void reload() }
    document.addEventListener("visibilitychange", visible)
    return () => { clearInterval(timer); document.removeEventListener("visibilitychange", visible) }
  }, [reload, active, v.state, st.owner, upgradeOnly])

  // Refresh clock while any succeeded receipt is still visible so it auto-retires after UPGRADE_RECEIPT_TTL_MS.
  const hasVisibleSucceeded = Object.values(finishedAt).some((ts) => Date.now() - ts < UPGRADE_RECEIPT_TTL_MS)
  useEffect(() => {
    if (!hasVisibleSucceeded) return
    const tmr = setInterval(() => setNowTick(Date.now()), 5000)
    return () => clearInterval(tmr)
  }, [hasVisibleSucceeded])

  const prevPolicyExec = useRef<{ id: string; exec?: boolean }>({ id: v.id, exec: v.node?.host?.policy?.policy.exec })
  const policyExec = v.node?.host?.policy?.policy.exec
  useEffect(() => {
    const prev = prevPolicyExec.current
    if (prev.id === v.id && typeof prev.exec === "boolean" && typeof policyExec === "boolean" && prev.exec !== policyExec) {
      if (st.owner && v.state !== "revoked" && !upgradeOnly) {
        void reload(true)
        void refreshHarnesses(v.id)
      }
    }
    prevPolicyExec.current = { id: v.id, exec: policyExec }
  }, [policyExec, v.id, v.state, st.owner, upgradeOnly, reload, refreshHarnesses])

  const unavailable = !!data?.error || !!error

  const upgrade = useCallback(async (h: HarnessUpdate, retry = false) => {
    const versions = updateTargets(h)
    const selfUpdate = selfUpdateTargets(h)
    if (
      sending.current ||
      !h.can_upgrade ||
      (!Object.keys(versions).length && !selfUpdate.length) ||
      !v.linked ||
      v.state !== "active" ||
      !st.owner ||
      data?.error
    ) return
    sending.current = true
    setRequesting(h.harness)
    setMessage("")
    try {
      const result = await api.upgradeHarness(
        v.id,
        h.harness,
        "hup_" + crypto.randomUUID().replaceAll("-", ""),
        versions,
        retry,
        selfUpdate,
      )
      if (mounted.current) {
        setData((prev) => {
          if (!prev) return prev
          const next = { ...prev, runs: { ...prev.runs, [h.harness]: result.receipt } }
          cache.set(v.id, next)
          return next
        })
      }
    } catch (e) {
      if (mounted.current) setMessage((e as Error).message)
    } finally {
      sending.current = false
      if (mounted.current) {
        setRequesting(null)
        void reload()
      }
    }
  }, [v.id, v.linked, v.state, data?.error, reload])

  const upgradeAvailable = useCallback(async () => {
    const targets = availableUpgradableHarnesses(data, probeReport)
    if (sending.current || !targets.length || !v.linked || v.state !== "active" || !st.owner || data?.error) return
    sending.current = true
    setRequesting(targets.length === 1 ? targets[0].harness : "__all__")
    setMessage("")
    try {
      for (const h of targets) {
        const versions = updateTargets(h)
        if (!Object.keys(versions).length) continue
        const result = await api.upgradeHarness(
          v.id,
          h.harness,
          "hup_" + crypto.randomUUID().replaceAll("-", ""),
          versions,
          false,
          [],
        )
        if (mounted.current) {
          setData((prev) => {
            if (!prev) return prev
            const next = { ...prev, runs: { ...prev.runs, [h.harness]: result.receipt } }
            cache.set(v.id, next)
            return next
          })
        }
      }
    } catch (e) {
      if (mounted.current) setMessage((e as Error).message)
    } finally {
      sending.current = false
      if (mounted.current) {
        setRequesting(null)
        void reload()
      }
    }
  }, [data, probeReport, v.id, v.linked, v.state, reload])

  const setNodeAutoUpgrade = useCallback(async (enabled: boolean) => {
    if (!st.owner || v.state === "revoked" || savingAuto) return
    setSavingAuto("__node__")
    setMessage("")
    try {
      const policy = await api.setHarnessAutoUpgrade(v.id, { enabled })
      if (mounted.current) {
        setData((prev) => {
          if (!prev) return prev
          const next = { ...prev, auto_upgrade: policy }
          cache.set(v.id, next)
          return next
        })
      }
    } catch (e) {
      if (mounted.current) setMessage((e as Error).message)
    } finally {
      if (mounted.current) setSavingAuto(null)
    }
  }, [v.id, v.state, savingAuto])

  const setHarnessAutoUpgrade = useCallback(async (harness: string, mode: HarnessAutoUpgradeMode) => {
    if (!st.owner || v.state === "revoked" || savingAuto) return
    setSavingAuto(harness)
    setMessage("")
    try {
      const policy = await api.setHarnessAutoUpgrade(v.id, { harness, mode })
      if (mounted.current) {
        setData((prev) => {
          if (!prev) return prev
          const next = { ...prev, auto_upgrade: policy }
          cache.set(v.id, next)
          return next
        })
      }
    } catch (e) {
      if (mounted.current) setMessage((e as Error).message)
    } finally {
      if (mounted.current) setSavingAuto(null)
    }
  }, [v.id, v.state, savingAuto])

  return {
    data,
    busy,
    error,
    message,
    requesting,
    savingAuto,
    finishedAt,
    unavailable,
    reload,
    upgrade,
    upgradeAvailable,
    setNodeAutoUpgrade,
    setHarnessAutoUpgrade,
  }
}

export type NodeHarnessUpdatesState = ReturnType<typeof useNodeHarnessUpdates>

/** Node-level auto-upgrade master toggle, rendered cleanly without explanatory walls of text. */
export function NodeAutoUpgradeBar({ state }: { state: NodeHarnessUpdatesState }) {
  useStore()
  const t = useT()
  if (!st.owner) return null
  const policy = state.data?.auto_upgrade ?? DEFAULT_AUTO_POLICY
  return (
    <div
      className="devices-surface flex items-center justify-between gap-3 px-4 py-3"
      data-harness-auto-upgrade-card
    >
      <div className="min-w-0">
        <div className="type-callout font-medium text-foreground">{t("devices:harnessUpdates.autoNodeTitle")}</div>
        <p className="type-footnote text-muted-foreground">{t("devices:harnessUpdates.autoNodeSub")}</p>
      </div>
      <Switch
        size="sm"
        checked={policy.enabled}
        disabled={!st.owner || !state.data || state.unavailable || state.savingAuto !== null}
        onChange={(e) => void state.setNodeAutoUpgrade(e.currentTarget.checked)}
        aria-label={t("devices:harnessUpdates.autoNodeTitle")}
        data-harness-auto-upgrade-node
      />
    </div>
  )
}

/** Shared notice whenever a Node's policy (`policy.json` -> `exec: false`) blocks remote actions. */
export function ExecDeniedNotice({
  local = false,
  context = "upgrade",
  onOpenTab,
}: {
  local?: boolean
  context?: "install" | "upgrade"
  onOpenTab?: (tab: NodeTab) => void
}) {
  const t = useT()
  return (
    <div
      className="flex flex-col gap-1.5 rounded-lg bg-muted/45 px-3 py-2.5 type-footnote"
      data-harness-blocked-reason="exec_denied"
    >
      <div className="flex items-start gap-1.5 font-medium text-foreground">
        <LockIcon className="mt-0.5 size-3.5 shrink-0 text-muted-foreground" aria-hidden />
        <span>
          {t(
            context === "install"
              ? "devices:harnessUpdates.execDenied.installTitle"
              : "devices:harnessUpdates.execDenied.upgradeTitle",
          )}
        </span>
      </div>
      <p className="text-muted-foreground">
        {t(
          local
            ? "devices:harnessUpdates.execDenied.detailLocal"
            : "devices:harnessUpdates.execDenied.detailRemote",
        )}
      </p>
      {onOpenTab && (
        <div>
          <button
            type="button"
            className="devices-link inline-flex items-center gap-0.5 type-footnote"
            onClick={() => onOpenTab("settings")}
            data-open-access-policy
          >
            <span>{t("devices:harnessUpdates.execDenied.openSettings")}</span>
            <ChevronRightIcon className="size-3.5" aria-hidden />
          </button>
        </div>
      )}
    </div>
  )
}

/** Compact on-row upgrade bar: never renders "succeeded" beside an upgrade CTA, preserving unmet requirement notices. */
export function HarnessUpgradeBanner({
  h,
  receipt,
  finishedAtMs,
  autoFailed,
  requesting,
  disabled,
  retry,
  showButton = true,
  suppressExecDenied = false,
  local = false,
  onOpenTab,
  upgrade,
}: {
  h: HarnessUpdate
  receipt?: HarnessReceipt | null
  finishedAtMs?: number | null
  autoFailed?: Record<string, string> | null
  requesting: boolean
  disabled: boolean
  retry: boolean
  showButton?: boolean
  suppressExecDenied?: boolean
  local?: boolean
  onOpenTab?: (tab: NodeTab) => void
  upgrade: (retry: boolean) => void
}) {
  const t = useT()
  const versions = updateTargets(h)
  const canAction = showButton && hasUpgradeAction(h)
  const showReceipt = isReceiptVisible(receipt, canAction, finishedAtMs)
  const status = showReceipt ? receiptStatus(receipt) : null
  const activeSessions = h.active_sessions ?? 0
  const autoFailedTargets = autoFailed ? Object.entries(autoFailed) : []
  const blockedReason = suppressExecDenied && h.blocked_reason === "exec_denied" ? undefined : h.blocked_reason
  const detail =
    receipt?.state.state === "unknown"
      ? receipt.state.reason
      : receipt?.state.state === "finished"
        ? receipt.state.error?.safe_detail
        : null

  const requirementUnmet = hasUnmetRequirement(h)
  const unmetDetail = unmetRequirementComponents(h)
    .map((c) => `${c.name} ${c.installed ?? "—"} < ${c.minimum ?? "—"}`)
    .join(" · ")

  if (!canAction && !showReceipt && !requesting && !blockedReason && autoFailedTargets.length === 0 && !requirementUnmet) return null

  const upgradableSummary = Object.keys(versions).length > 0
    ? h.components
        .filter((c) => c.can_upgrade && c.state === "available" && c.latest && c.latest !== c.installed)
        .map((c) => `${c.name} ${c.installed ?? "—"} → ${c.latest}`)
    : []

  const buttonLabel = requesting
    ? t("devices:harnessUpdates.requesting")
    : status === "waiting"
      ? t("devices:harnessUpdates.waiting")
      : status === "running"
        ? t("devices:harnessUpdates.running")
        : status === "unknown" && retry
          ? t("devices:harnessUpdates.retry")
          : activeSessions > 0
            ? t("devices:harnessUpdates.upgradeWhenIdle")
            : t("devices:harnessUpdates.upgrade")

  return (
    <div className="flex flex-col gap-2 border-t border-border/60 pt-2">
      {requirementUnmet && status !== "waiting" && status !== "running" && (
        <p
          className="rounded-lg bg-attention/10 px-2.5 py-1.5 type-footnote text-attention"
          role="alert"
          data-harness-requirement-unmet
        >
          {t("devices:harnessUpdates.requirementUnmetNotice", { detail: unmetDetail || h.name })}
        </p>
      )}
      {autoFailedTargets.length > 0 && (
        <div
          className="rounded-lg bg-destructive/10 px-3 py-1.5 type-footnote text-destructive"
          role="alert"
          data-harness-auto-failed={h.harness}
        >
          {t("devices:harnessUpdates.autoFailedNote", {
            detail: autoFailedTargets
              .map(([compId, version]) => `${h.components.find((c) => c.id === compId)?.name ?? compId} → ${version}`)
              .join("; "),
          })}
        </div>
      )}
      {activeSessions > 0 && canAction && status !== "waiting" && status !== "running" && (
        <p className="type-footnote text-attention" data-harness-active-sessions={activeSessions}>
          {t("devices:harnessUpdates.activeSessionsNotice", { count: activeSessions })}
        </p>
      )}
      {blockedReason && status !== "waiting" && status !== "running" && (
        blockedReason === "exec_denied" ? (
          <ExecDeniedNotice local={local} context="upgrade" onOpenTab={onOpenTab} />
        ) : (
          <p className="type-footnote text-muted-foreground" data-harness-blocked-reason={blockedReason}>
            {t(`devices:harnessUpdates.blockReason.${blockedReason}`)}
          </p>
        )
      )}
      {(upgradableSummary.length > 0 || canAction || status) && (
        <div className="flex flex-wrap items-center justify-between gap-2">
          {upgradableSummary.length > 0 && (
            <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 type-footnote text-muted-foreground">
              {upgradableSummary.map((line) => (
                <span key={line} className="font-mono text-foreground">{line}</span>
              ))}
            </div>
          )}
          <div className="flex flex-wrap items-center gap-2">
            {canAction && (
              <Button
                size="sm"
                disabled={disabled || !h.can_upgrade || status === "running" || status === "waiting" || (status === "unknown" && !retry)}
                onClick={() => upgrade(status === "unknown")}
                data-harness-upgrade={h.harness}
              >
                {requesting || status === "running" || status === "waiting" ? <Spinner /> : <DownloadIcon />}
                {buttonLabel}
              </Button>
            )}
            {status && (
              <span
                role="status"
                className={status === "failed" || status === "unknown" ? "type-footnote text-attention" : "type-footnote text-muted-foreground"}
                data-harness-upgrade-result={status}
              >
                {t(`devices:harnessUpdates.result.${status}`)}
              </span>
            )}
          </div>
        </div>
      )}
      {status === "unknown" && (
        <p className="type-footnote text-muted-foreground">
          {t(retry ? "devices:harnessUpdates.unknownRetry" : "devices:harnessUpdates.unknown")}
        </p>
      )}
      {(status === "failed" || status === "unknown") && detail && (
        <p
          className="rounded-lg bg-attention/10 px-2.5 py-1.5 type-footnote text-attention break-words whitespace-pre-wrap"
          role="alert"
          data-harness-upgrade-detail
        >
          {detail}
        </p>
      )}
    </div>
  )
}

/** Secondary component version breakdown, manual self-updater (tucked in Details), and per-tool auto-upgrade switch. */
export function HarnessUpgradeDetails({
  h,
  receipt,
  policy,
  requesting,
  disabled,
  savingAuto,
  canEditAuto,
  onSelfUpdate,
  onAutoMode,
}: {
  h: HarnessUpdate
  receipt?: HarnessReceipt | null
  policy: HarnessAutoUpgradePolicy
  requesting?: boolean
  disabled?: boolean
  savingAuto: boolean
  canEditAuto: boolean
  onSelfUpdate?: () => void
  onAutoMode: (mode: HarnessAutoUpgradeMode) => void
}) {
  const t = useT()
  const autoSupported = supportsAutoUpgrade(h)
  const autoEffective = effectiveAutoUpgrade(policy, h.harness)
  const autoOverridden = isAutoUpgradeOverridden(policy, h.harness)
  const selfTargets = selfUpdateTargets(h)
  const status = receiptStatus(receipt)
  const showManualSelfUpdate =
    st.owner &&
    selfTargets.length > 0 &&
    h.can_upgrade &&
    status !== "succeeded" &&
    status !== "running" &&
    status !== "waiting" &&
    !hasUpgradeAction(h)

  const autoHint = !autoSupported
    ? t("devices:harnessUpdates.autoUnsupported")
    : autoOverridden
      ? t(autoEffective ? "devices:harnessUpdates.autoOverrideOn" : "devices:harnessUpdates.autoOverrideOff")
      : t(autoEffective ? "devices:harnessUpdates.autoInheritOn" : "devices:harnessUpdates.autoInheritOff")

  const formatComponentReason = (reason: NonNullable<(typeof h.components)[number]["reason"]>) => {
    const mapped = componentReasonI18n(reason)
    return t(mapped.key as "devices:harnessUpdates.external", mapped.params)
  }

  return (
    <div className="flex flex-col gap-3">
      {!!h.components.length && (
        <div className="flex flex-col gap-2">
          <span className="type-footnote font-medium text-foreground">{t("devices:harnessUpdates.versionsLabel")}</span>
          <ul className="flex flex-col gap-2 type-footnote">
            {h.components.map((c) => {
              const reasonText = c.reason ? formatComponentReason(c.reason) : null
              return (
                <li key={c.id} data-harness-update-component={c.id}>
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-medium text-foreground">{c.name}</span>
                    <span className="font-mono text-muted-foreground">
                      {c.installed ?? "—"}
                      {c.latest && c.latest !== c.installed ? " → " + c.latest : ""}
                    </span>
                    <Badge
                      tone={
                        c.state === "available" || c.state === "check_failed"
                          ? "warning"
                          : c.state === "current"
                            ? "success"
                            : "neutral"
                      }
                    >
                      {t(`devices:harnessUpdates.state.${c.state}`)}
                    </Badge>
                    {c.state !== "not_installed" && (
                      <Badge tone="neutral" data-component-source={c.source}>
                        {t(`devices:harnessUpdates.source.${c.source}`)}
                      </Badge>
                    )}
                    {c.minimum && (
                      <Badge
                        tone={
                          c.requirement_met === false
                            ? "warning"
                            : c.requirement_met === true
                              ? "success"
                              : "neutral"
                        }
                        data-component-minimum={c.minimum}
                        data-component-requirement={
                          c.requirement_met === false
                            ? "unmet"
                            : c.requirement_met === true
                              ? "met"
                              : "unknown"
                        }
                      >
                        {t(
                          c.requirement_met === false
                            ? "devices:harnessUpdates.minimumUnmet"
                            : c.requirement_met === true
                              ? "devices:harnessUpdates.minimumMet"
                              : "devices:harnessUpdates.minimumRequired",
                          { minimum: c.minimum },
                        )}
                      </Badge>
                    )}
                  </div>
                  {c.upgrade_method === "unsupported" && c.state !== "not_installed" && (
                    <p className="mt-1 text-muted-foreground" data-component-unsupported>
                      {reasonText || t("devices:harnessUpdates.external")}
                    </p>
                  )}
                  {c.state === "check_failed" && reasonText && (
                    <p className="mt-1 text-attention" data-component-check-failed>
                      {reasonText}
                    </p>
                  )}
                  {c.state === "check_on_upgrade" && (
                    <div className="mt-1 flex flex-wrap items-center gap-2">
                      <p className="text-muted-foreground">{t("devices:harnessUpdates.checkOnUpgradeNote")}</p>
                      {showManualSelfUpdate && onSelfUpdate && (
                        <Button
                          size="xs"
                          variant="outline"
                          disabled={disabled || requesting}
                          onClick={onSelfUpdate}
                          data-harness-upgrade-manual={h.harness}
                        >
                          {requesting ? <Spinner /> : <DownloadIcon />}
                          {t("devices:harnessUpdates.checkAndUpgrade")}
                        </Button>
                      )}
                    </div>
                  )}
                </li>
              )
            })}
          </ul>
        </div>
      )}

      {canEditAuto && (
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/60 pt-2">
          <div className="min-w-0">
            <div className="type-callout text-foreground">{t("devices:harnessUpdates.autoHarnessTitle")}</div>
            <div className="type-footnote text-muted-foreground">{autoHint}</div>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            {autoSupported && autoOverridden && (
              <Button
                size="xs"
                variant="ghost"
                disabled={savingAuto}
                onClick={() => onAutoMode("inherit")}
                data-harness-auto-upgrade-reset={h.harness}
              >
                {t("devices:harnessUpdates.autoReset")}
              </Button>
            )}
            <Switch
              size="sm"
              checked={autoSupported && autoEffective}
              disabled={savingAuto || !autoSupported}
              onChange={(e) => onAutoMode(e.currentTarget.checked ? "on" : "off")}
              aria-label={t("devices:harnessUpdates.autoHarnessAria", { name: h.name })}
              data-harness-auto-upgrade={h.harness}
            />
          </div>
        </div>
      )}
    </div>
  )
}
