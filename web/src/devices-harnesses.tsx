/* Node AI Tools tab: groups tools into 在用 / 可用 / 已收起 (in_use / available / collapsed),
 * strips regex model guessing down to a 2-line model view + searchable drawer, wires one-step
 * Device Flow login + OS-accurate command fallbacks, and enforces Bug #1/#2/#4/#6 fixes. */
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react"
import {
  ArrowUpCircleIcon,
  CheckIcon,
  ChevronDownIcon,
  CopyIcon,
  DownloadIcon,
  KeyRoundIcon,
  RefreshCwIcon,
} from "lucide-react"
import { api, type RNodeHarness, type RNodeHarnessReport, type RRuntime } from "@/api"
import { ActorAvatar } from "@/components/actor-avatar"
import { Badge } from "@/components/affect/badge-clean"
import { HarnessMark } from "@/components/harness-mark"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { isUpgradeOnlyLink, upgradeCard, type NodeView } from "@/device-model"
import { useDevices } from "@/devices-data"
import { HarnessLoginDialog } from "@/devices-harness-login"
import {
  DEFAULT_AUTO_POLICY,
  ExecDeniedNotice,
  HarnessUpgradeBanner,
  HarnessUpgradeDetails,
  NodeAutoUpgradeBar,
  type NodeHarnessUpdatesState,
} from "@/devices-harness-updates"
import { ModelDrawer } from "@/devices-model-drawer"
import type { NodeActions } from "@/devices-node-actions"
import { UpgradeSteps } from "@/devices-upgrade"
import {
  availableUpgradableHarnesses,
  effectiveTakeover,
  mergeNodeHarnesses,
  receiptStatus,
  type HarnessAutoUpgradePolicy,
  type MergedNodeHarness,
} from "@/harness-update-status"
import { useT } from "@/i18n"
import { date } from "@/i18n/format"
import type { NodeTab } from "@/node-detail-model"
import {
  adapterInstallCliCommand,
  attentionActionFor,
  authRecoveryMeta,
  effectiveDegradedReason,
  formatInstallCommand,
  harnessState,
  isManagedAttention,
  partitionNodeHarnesses,
} from "@/node-harness-model"
import { canInstallRuntime } from "@/runtime-status"
import { setRuntimes, st, toast, useRuntimesQuery, useStore } from "@/store"
import { cn } from "cn"

type HarnessActionSlice = Pick<
  NodeActions,
  "harnessBusy" | "harnessError" | "probeHarnesses" | "harnessUpdates" | "canUpgrade" | "upgradeBusy" | "startUpgrade"
>

const COPY_FEEDBACK_MS = 1800
const LOCAL_INSTALL_POLL_MS = 1500
const EMPTY_RUNTIMES: RRuntime[] = []

/** Project one local `/api/runtimes` record into the strict `RNodeHarness` contract. */
function runtimeToNodeHarness(
  rt: RRuntime,
  opts: { pending?: boolean; message?: string; restart?: boolean },
): RNodeHarness {
  const setup = rt.setup
  const active = !!opts.pending || setup?.state === "installing"
  const installError = opts.message || setup?.error || null
  const hasComponentPresence = !!setup?.components.some((c) => c.status === "installed" || !!c.detected)
  const installed =
    rt.ok ||
    active ||
    !!installError ||
    !!opts.restart ||
    hasComponentPresence ||
    (setup != null ? setup.state !== "not_installed" : true)

  let degraded: RNodeHarness["degraded_reason"] = null
  if (active) degraded = "installing"
  else if (!rt.ok) {
    if (installError) degraded = "install_failed"
    else if (setup?.state === "unknown") degraded = "probe_unknown"
    else if (setup?.state === "unavailable") degraded = canInstallRuntime(rt, opts.message) ? "adapter_missing" : "runtime_incompatible"
    else if (setup?.state === "not_installed") degraded = hasComponentPresence || opts.restart ? "adapter_missing" : null
    else degraded = "session_unavailable"
  }

  return {
    id: rt.id,
    name: rt.name,
    available: active ? false : rt.ok,
    installed,
    version: rt.version || "",
    adapter_version: rt.adapter_version ?? null,
    models: rt.models ?? [],
    default_model: rt.default_model ?? undefined,
    degraded_reason: degraded,
    error: rt.error ?? null,
    install_hint: rt.install_hint ?? undefined,
    takeover: rt.ok ? "standby" : "unmanaged",
    sessions_30d: 0,
    device_flow_supported: false,
    setup: setup
      ? {
          state: active ? "installing" : setup.state,
          can_install: canInstallRuntime(rt, opts.message),
          reason: setup.reason ?? undefined,
          help: setup.help ?? undefined,
          error: installError ?? undefined,
          components: setup.components.map((c) => ({
            id: c.id,
            name: c.name,
            package: c.package,
            status: c.status,
            version: c.version ?? undefined,
            path: c.path ?? undefined,
            detected: c.detected ? { path: c.detected.path, version: c.detected.version ?? undefined } : undefined,
          })),
        }
      : null,
  }
}

/** Merge per-Node probe evidence with local runtime setup metadata into one coherent report. */
function buildUnifiedReport(
  v: NodeView,
  report: RNodeHarnessReport | undefined,
  runtimes: readonly RRuntime[] | undefined,
  pending: readonly string[],
  messages: Record<string, string>,
  restarts: readonly string[],
): RNodeHarnessReport | undefined {
  if (!v.local || !runtimes) {
    if (!report || (pending.length === 0 && Object.values(messages).every((m) => !m))) return report
    return {
      ...report,
      harnesses: report.harnesses.map((h) => {
        const isPending = pending.includes(h.id)
        const msg = messages[h.id]
        if (!isPending && !msg) return h
        const active = isPending || h.setup?.state === "installing"
        return {
          ...h,
          available: active ? false : h.available,
          degraded_reason: active ? "installing" : msg ? "install_failed" : h.degraded_reason,
          setup: h.setup
            ? {
                ...h.setup,
                state: active ? "installing" : h.setup.state,
                can_install: active ? false : h.setup.can_install,
                error: msg || h.setup.error,
              }
            : null,
        }
      }),
    }
  }
  const byId = new Map(runtimes.map((rt) => [rt.id, rt]))
  if (report?.state === "reported" && report.harnesses.length > 0) {
    const merged: RNodeHarness[] = report.harnesses.map((h) => {
      const rt = byId.get(h.id)
      const isPending = pending.includes(h.id)
      const msg = messages[h.id]
      const hasRestart = restarts.includes(h.id)
      if (!rt && !isPending && !msg && !hasRestart) return h
      const fallback = rt ? runtimeToNodeHarness(rt, { pending: isPending, message: msg, restart: hasRestart }) : null
      const active = isPending || h.setup?.state === "installing" || rt?.setup?.state === "installing"
      const mergedSetup = h.setup ?? fallback?.setup ?? null
      return {
        ...h,
        available: active ? false : h.available,
        degraded_reason: active
          ? "installing"
          : msg
            ? "install_failed"
            : h.degraded_reason ?? fallback?.degraded_reason ?? null,
        error: h.error ?? fallback?.error ?? null,
        install_hint: h.install_hint ?? fallback?.install_hint,
        setup: mergedSetup
          ? {
              ...mergedSetup,
              state: active ? "installing" : mergedSetup.state,
              can_install: rt ? canInstallRuntime(rt, msg) : mergedSetup.can_install,
              error: msg || mergedSetup.error || undefined,
            }
          : null,
      }
    })
    return { ...report, harnesses: merged }
  }
  return {
    state: "reported",
    checked_at: report?.checked_at ?? null,
    attempted_at: report?.attempted_at ?? null,
    stale: false,
    refreshing: report?.refreshing ?? false,
    error: report?.error ?? null,
    harnesses: runtimes.map((rt) =>
      runtimeToNodeHarness(rt, {
        pending: pending.includes(rt.id),
        message: messages[rt.id],
        restart: restarts.includes(rt.id),
      }),
    ),
  }
}

/** Unified per-Node AI Tools panel partitioned into 在用 / 可用 / 已收起. */
export function NodeHarnesses({
  v,
  actions,
  onOpenTab,
  initialLoginTool,
  onClearInitialLogin,
  children,
}: {
  v: NodeView
  actions?: HarnessActionSlice
  onOpenTab?: (tab: NodeTab) => void
  initialLoginTool?: { id: string; name: string } | null
  onClearInitialLogin?: () => void
  children?: ReactNode
}) {
  useStore()
  const t = useT()
  const { harnesses, harnessesError, hubVersion, refreshHarnesses, reloadHarnesses, reloadMaintenanceLog } = useDevices()
  const { data: runtimes = EMPTY_RUNTIMES, refetch: refetchRuntimes, isFetched: runtimesFetched } = useRuntimesQuery()
  const updates = actions?.harnessUpdates
  const [localBusy, setLocalBusy] = useState(false)
  const [localError, setLocalError] = useState("")
  const [pending, setPending] = useState<string[]>([])
  const [messages, setMessages] = useState<Record<string, string>>({})
  const [restarts, setRestarts] = useState<string[]>([])
  const [inUseOpen, setInUseOpen] = useState(true)
  const [availableOpen, setAvailableOpen] = useState(true)
  const [collapsedOpen, setCollapsedOpen] = useState(false)
  const [stateBusy, setStateBusy] = useState<string | null>(null)
  const [drawerTool, setDrawerTool] = useState<RNodeHarness | null>(null)
  const [loginTool, setLoginTool] = useState<{ id: string; name: string } | null>(null)
  const mounted = useRef(true)

  useEffect(() => {
    if (initialLoginTool) {
      setLoginTool(initialLoginTool)
      onClearInitialLogin?.()
    }
  }, [initialLoginTool, onClearInitialLogin])

  useEffect(() => {
    mounted.current = true
    return () => { mounted.current = false }
  }, [])

  const rawReport = harnesses?.[v.id]
  const effectiveRuntimes = v.local && runtimes.length > 0 ? runtimes : undefined
  const r = useMemo(
    () => buildUnifiedReport(v, rawReport, effectiveRuntimes, pending, messages, restarts),
    [v, rawReport, effectiveRuntimes, pending, messages, restarts],
  )

  const busy = actions?.harnessBusy ?? localBusy
  const effectiveHarnessesError = actions?.harnessError || harnessesError
  const upgradeOnly = isUpgradeOnlyLink(v) || r?.state === "upgrade_required"
  const offline = !v.linked || r?.state === "offline"
  const stale = !!r?.stale || offline
  const initialLocalLoading = v.local && !rawReport && !runtimesFetched && runtimes.length === 0

  const refresh = useCallback(async () => {
    if (!v.linked || isUpgradeOnlyLink(v) || v.state === "pending" || v.state === "revoked") return
    if (actions) {
      await actions.probeHarnesses()
      return
    }
    if (localBusy) return
    setLocalBusy(true)
    setLocalError("")
    try {
      await refreshHarnesses(v.id)
    } catch (e) {
      if (mounted.current) setLocalError((e as Error).message)
    } finally {
      if (mounted.current) setLocalBusy(false)
    }
  }, [actions, localBusy, refreshHarnesses, v])

  const installingIds = useMemo(() => {
    const active = new Set(pending)
    for (const h of r?.harnesses ?? []) {
      if (h.setup?.state === "installing") active.add(h.id)
    }
    return [...active].sort()
  }, [pending, r])

  useEffect(() => {
    if (installingIds.length === 0 || !v.linked || upgradeOnly) return
    const timer = window.setInterval(() => {
      if (document.hidden) return
      if (v.local) {
        void refetchRuntimes().then((res) => {
          if (res.data) setRuntimes(res.data)
        })
      }
      reloadHarnesses()
    }, LOCAL_INSTALL_POLL_MS)
    return () => clearInterval(timer)
  }, [installingIds.length, refetchRuntimes, reloadHarnesses, upgradeOnly, v.linked, v.local])

  const installAdapter = useCallback(async (id: string) => {
    if (pending.includes(id) || !v.linked || v.state !== "active" || !st.owner) return
    setMessages((m) => { const next = { ...m }; delete next[id]; return next })
    setPending((p) => (p.includes(id) ? p : [...p, id]))
    try {
      const res = v.local ? await api.installHarness(id) : await api.installNodeHarness(v.id, id)
      if (!mounted.current) return
      if ("restart" in res && res.restart) {
        setRestarts((list) => (list.includes(id) ? list : [...list, id]))
      }
      if (!res.accepted) {
        setPending((p) => p.filter((x) => x !== id))
        setMessages((m) => ({ ...m, [id]: t("shell:runtimeSetup.notAccepted") }))
        toast(t("devices:harness.action.installNotAccepted"))
        return
      }
      reloadHarnesses()
      reloadMaintenanceLog()
      if (v.local) void refetchRuntimes().then((q) => { if (q.data) setRuntimes(q.data) })
    } catch (e) {
      if (!mounted.current) return
      setPending((p) => p.filter((x) => x !== id))
      setMessages((m) => ({ ...m, [id]: (e as Error).message }))
    } finally {
      if (mounted.current && !v.local) setPending((p) => p.filter((x) => x !== id))
    }
  }, [pending, refetchRuntimes, reloadHarnesses, reloadMaintenanceLog, t, v.id, v.linked, v.local, v.state])

  const setToolState = useCallback(async (harnessId: string, nextState: "enabled" | "disabled" | "auto") => {
    if (!st.owner || stateBusy) return
    setStateBusy(harnessId)
    try {
      await api.setNodeHarnessState(v.id, harnessId, { state: nextState })
      reloadHarnesses()
      reloadMaintenanceLog()
    } catch (e) {
      toast((e as Error).message)
    } finally {
      if (mounted.current) setStateBusy(null)
    }
  }, [reloadHarnesses, reloadMaintenanceLog, stateBusy, v.id])

  const error = localError || effectiveHarnessesError
  const showUpdatesChrome = !!updates && !upgradeOnly && !offline
  const merged = useMemo(
    () => (upgradeOnly ? [] : mergeNodeHarnesses(r, updates?.data)),
    [r, updates?.data, upgradeOnly],
  )
  const { inUse, available, collapsed } = useMemo(() => partitionNodeHarnesses(merged), [merged])
  const localRuntimeById = useMemo(() => new Map(runtimes.map((rt) => [rt.id, rt])), [runtimes])
  const policy = updates?.data?.auto_upgrade ?? DEFAULT_AUTO_POLICY
  const updatesUnavailable = !!updates?.data?.error || !!updates?.error
  const canManageInstall = st.owner && v.linked && v.state === "active" && !offline && !upgradeOnly
  const upgradableCount = showUpdatesChrome ? availableUpgradableHarnesses(updates?.data, r).length : 0
  const nodeOs = v.node?.host?.os ?? (v.local ? v.device?.os : null) ?? null
  const execAllowed = v.local ? true : r?.exec_allowed !== false

  const effectiveHub = v.hubVersion || hubVersion || ""
  const older = v.protocolOlder ?? v.node?.protocol_older ?? null
  const up = upgradeCard(v, effectiveHub)
  const canUpgradeNode = !v.local && older !== "hub" && !!actions?.canUpgrade && !!v.node?.upgrade?.can

  const renderToolRow = (item: MergedNodeHarness) => (
    <ToolRow
      key={item.id}
      v={v}
      item={item}
      stale={stale}
      busy={busy}
      stateBusy={stateBusy === item.id}
      canManageInstall={canManageInstall}
      execAllowed={execAllowed}
      nodeOs={nodeOs}
      installing={pending.includes(item.id) || item.probe?.setup?.state === "installing"}
      pendingInstall={pending.includes(item.id)}
      restart={restarts.includes(item.id)}
      localRuntime={localRuntimeById.get(item.id)}
      updates={showUpdatesChrome ? updates : undefined}
      policy={policy}
      onOpenTab={onOpenTab}
      onRefresh={() => void refresh()}
      onInstall={() => void installAdapter(item.id)}
      onSetState={(next) => void setToolState(item.id, next)}
      onOpenDrawer={() => { if (item.probe) setDrawerTool(item.probe) }}
      onStartLogin={() => setLoginTool({ id: item.id, name: item.name })}
    />
  )

  return (
    <section className="flex min-w-0 flex-col gap-4" data-node-harnesses={v.id} data-node-harness-state={stale ? "stale" : r?.state ?? "unreported"}>
      <header className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex min-w-0 flex-wrap items-center gap-2.5">
          <h2 className="type-headline text-foreground">{t("devices:harness.title")}</h2>
          {execAllowed ? (
            <Badge tone="neutral" size="sm" data-node-exec-badge="allowed">{t("devices:harness.execAllowed")}</Badge>
          ) : (
            <Badge tone="warning" size="sm" data-node-exec-badge="denied">{t("devices:harness.execDenied")}</Badge>
          )}
          {r?.checked_at && (
            <span className="type-footnote text-muted-foreground" data-node-harness-checked>
              {t("devices:harness.checked", { at: date(r.checked_at, { dateStyle: "short", timeStyle: "medium" }) })}
            </span>
          )}
        </div>

        <span className="flex flex-wrap items-center gap-2">
          {showUpdatesChrome && st.owner && upgradableCount > 0 && (
            <Button
              size="sm"
              disabled={!v.linked || v.state !== "active" || updatesUnavailable || updates?.requesting !== null}
              onClick={() => void updates?.upgradeAvailable()}
              data-harness-upgrade-all
            >
              {updates?.requesting === "__all__" ? <Spinner /> : <DownloadIcon />}
              {t("devices:nodeOverview.actionUpgradeHarnessesAll", { count: upgradableCount })}
            </Button>
          )}
          {showUpdatesChrome && st.owner && (
            <Button
              size="sm"
              variant="outline"
              disabled={updates?.busy || !v.linked || v.state === "pending" || v.state === "revoked"}
              onClick={() => void updates?.reload(true)}
              data-harness-update-check
            >
              {updates?.busy || updates?.data?.report?.checking ? <Spinner /> : <RefreshCwIcon />}
              {t("devices:harnessUpdates.check")}
            </Button>
          )}
          <Button
            size="sm"
            variant="ghost"
            disabled={busy || !v.linked || v.state === "pending" || v.state === "revoked"}
            onClick={() => void refresh()}
            data-node-harness-refresh
          >
            {busy || r?.refreshing ? <Spinner /> : <RefreshCwIcon />}
            {t("devices:harness.refresh")}
          </Button>
        </span>
      </header>

      <div className="flex min-w-0 flex-col gap-4" aria-live="polite" data-harness-updates={showUpdatesChrome ? v.id : undefined}>
        {upgradeOnly && (
          <div className="devices-surface flex flex-col gap-3 px-4 py-3.5" data-node-harness-upgrade-required>
            <div className="flex items-start gap-2.5">
              <ArrowUpCircleIcon className="mt-0.5 size-4 shrink-0 text-destructive" aria-hidden />
              <div className="min-w-0 flex-1">
                <div className="type-callout font-medium text-foreground">
                  {t(older === "hub" ? "devices:harness.upgradeRequiredHubTitle" : "devices:harness.upgradeRequiredTitle")}
                </div>
                <p className="mt-0.5 type-footnote text-pretty text-muted-foreground">
                  {older === "hub"
                    ? t("devices:harness.upgradeRequiredHub", { from: v.version || "?", to: effectiveHub || "?" })
                    : v.version && effectiveHub
                      ? t("devices:harness.upgradeRequired", { from: v.version, to: effectiveHub })
                      : t("devices:harness.upgradeRequiredUnknown")}
                </p>
              </div>
              {canUpgradeNode && actions && (
                <Button
                  size="sm"
                  disabled={actions.upgradeBusy}
                  onClick={() => void actions.startUpgrade(false)}
                  data-node-harness-upgrade-btn
                >
                  {actions.upgradeBusy ? <Spinner /> : <ArrowUpCircleIcon />}
                  {effectiveHub ? t("devices:upgrade.nodeTo", { version: effectiveHub }) : t("devices:upgrade.nodeAction")}
                </Button>
              )}
            </div>
            {up.kind === "running" && <UpgradeSteps steps={up.steps} from={up.run.from_version} />}
          </div>
        )}

        {!upgradeOnly && offline && (
          <p className="type-footnote text-muted-foreground">
            {t(r?.checked_at ? "devices:harness.offlineCached" : "devices:harness.offline")}
          </p>
        )}

        {showUpdatesChrome && <NodeAutoUpgradeBar state={updates} />}

        {(error || r?.error) && (
          <div className="devices-surface px-4 py-2.5 type-footnote text-attention" role="alert" data-node-harness-error>
            <p className="font-medium">{t("devices:harness.readFailed")}</p>
            <p className="mt-1 break-words text-muted-foreground">{error || r?.error}</p>
          </div>
        )}

        {showUpdatesChrome && (updatesUnavailable || updates.message) && (
          <div className="rounded-xl bg-attention/10 px-4 py-2.5 type-footnote text-attention" role="alert" data-harness-update-error>
            <p className="font-medium">
              {t(updates.data?.code === "unsupported" ? "devices:harnessUpdates.oldNode" : "devices:harnessUpdates.unavailable")}
            </p>
            {(updates.message || updates.error || updates.data?.error) && (
              <p className="mt-1 break-words" data-harness-update-reason>
                {updates.message || updates.error || updates.data?.error}
              </p>
            )}
          </div>
        )}

        {initialLocalLoading && (
          <div className="flex justify-center py-6" data-node-harness-loading>
            <Spinner className="size-4 text-muted-foreground" />
          </div>
        )}

        {!upgradeOnly && inUse.length > 0 && (
          <HarnessSectionGroup
            kind="in_use"
            title={t("devices:harness.section.in_use")}
            count={inUse.length}
            tone={inUse.some(isManagedAttention) ? "warning" : "success"}
            open={inUseOpen}
            onToggle={() => setInUseOpen((o) => !o)}
          >
            <div className="harness-tool-list">{inUse.map(renderToolRow)}</div>
          </HarnessSectionGroup>
        )}

        {!upgradeOnly && available.length > 0 && (
          <HarnessSectionGroup
            kind="available"
            title={t("devices:harness.section.available")}
            count={available.length}
            tone="neutral"
            open={availableOpen}
            onToggle={() => setAvailableOpen((o) => !o)}
          >
            <div className="harness-tool-list">{available.map(renderToolRow)}</div>
          </HarnessSectionGroup>
        )}

        {!upgradeOnly && collapsed.length > 0 && (
          <HarnessSectionGroup
            kind="collapsed"
            title={t("devices:harness.section.collapsed")}
            count={collapsed.length}
            tone="neutral"
            open={collapsedOpen}
            onToggle={() => setCollapsedOpen((o) => !o)}
          >
            <div className="harness-tool-list">{collapsed.map(renderToolRow)}</div>
          </HarnessSectionGroup>
        )}

        {!upgradeOnly && !initialLocalLoading && merged.length === 0 && (
          <div className="devices-surface px-4 py-6 text-center type-callout text-muted-foreground" data-node-harness-empty>
            {t("devices:harness.unreported")}
          </div>
        )}

        {children && (
          <div className="mt-1" data-node-harness-manage>
            {children}
          </div>
        )}
      </div>

      {drawerTool && (
        <ModelDrawer
          open
          onClose={() => setDrawerTool(null)}
          toolName={drawerTool.name}
          defaultModel={drawerTool.default_model}
          defaultModelSource={drawerTool.default_model_source}
          models={drawerTool.models}
        />
      )}

      {loginTool && (
        <HarnessLoginDialog
          open
          onClose={() => setLoginTool(null)}
          nodeId={v.id}
          nodeName={v.local ? t("devices:map.localNode") : v.name}
          toolId={loginTool.id}
          toolName={loginTool.name}
          onSucceeded={() => {
            reloadHarnesses()
            reloadMaintenanceLog()
            if (actions) void actions.probeHarnesses()
          }}
        />
      )}
    </section>
  )
}

function HarnessSectionGroup({
  kind,
  title,
  count,
  tone,
  open,
  onToggle,
  children,
}: {
  kind: "in_use" | "available" | "collapsed"
  title: string
  count: number
  tone: "success" | "warning" | "neutral"
  open: boolean
  onToggle: () => void
  children: ReactNode
}) {
  const dotColor = tone === "success" ? "bg-success" : tone === "warning" ? "bg-attention" : "bg-muted-foreground/50"
  return (
    <section className="flex min-w-0 flex-col gap-2" data-harness-section={kind} data-open={open ? "true" : "false"}>
      <button
        type="button"
        className="harness-sec-toggle"
        aria-expanded={open}
        onClick={onToggle}
        data-harness-section-toggle={kind}
      >
        <span className={cn("size-2 shrink-0 rounded-full", dotColor)} aria-hidden />
        <span className="type-callout font-medium text-foreground">{title}</span>
        <Badge tone={tone} count={count} data-harness-section-count={kind} />
        <ChevronDownIcon className={cn("ml-auto size-4 shrink-0 text-muted-foreground transition-transform duration-150", open && "rotate-180")} aria-hidden />
      </button>
      {open && <div className="min-w-0">{children}</div>}
    </section>
  )
}

/** Single unified tool row inside `.harness-tool-list`: 2-line model summary + recovery or details. */
function ToolRow({
  v,
  item,
  stale,
  busy,
  stateBusy,
  canManageInstall,
  execAllowed,
  nodeOs,
  installing,
  pendingInstall,
  restart,
  localRuntime,
  updates,
  policy,
  onOpenTab,
  onRefresh,
  onInstall,
  onSetState,
  onOpenDrawer,
  onStartLogin,
}: {
  v: NodeView
  item: MergedNodeHarness
  stale: boolean
  busy: boolean
  stateBusy: boolean
  canManageInstall: boolean
  execAllowed: boolean
  nodeOs: string | null
  installing: boolean
  pendingInstall: boolean
  restart: boolean
  localRuntime?: RRuntime
  updates?: NodeHarnessUpdatesState
  policy: HarnessAutoUpgradePolicy
  onOpenTab?: (tab: NodeTab) => void
  onRefresh: () => void
  onInstall: () => void
  onSetState: (state: "enabled" | "disabled" | "auto") => void
  onOpenDrawer: () => void
  onStartLogin: () => void
}) {
  const t = useT()
  const [copiedKey, setCopiedKey] = useState<string | null>(null)
  const { probe, update, receipt, autoFailed } = item
  const state = probe ? harnessState(probe) : "unknown"
  const takeover = probe ? effectiveTakeover(probe) : "unmanaged"
  const reason = effectiveDegradedReason(item)
  const isDisabled = takeover === "disabled"
  const managedBroken = isManagedAttention(item)
  const undoUntil = probe?.disabled_undo_until ?? 0
  const canUndo = isDisabled && undoUntil > Date.now()
  const upgradeDisabled = !updates || !st.owner || !v.linked || v.state !== "active" || !!updates.unavailable || updates.requesting !== null

  const copyCommand = async (text: string, which: string) => {
    try {
      await navigator.clipboard.writeText(text)
      setCopiedKey(which)
      window.setTimeout(() => setCopiedKey(null), COPY_FEEDBACK_MS)
    } catch {
      toast(t("devices:diagnostics.copyFailed"))
    }
  }

  const models = probe?.models ?? []
  const defaultModel = probe?.default_model?.trim() || models[0] || ""
  const defaultSourceLabel = probe?.default_model_source
    ? t(`devices:harness.defaultModelSource.${probe.default_model_source}`)
    : null
  const servingBots = probe?.serving_bots ?? []

  const canInstall = canManageInstall && !!probe?.setup?.can_install && !installing
  const adapterCliCmd = adapterInstallCliCommand(item, v.local)
  const installCmd = formatInstallCommand(probe?.install_hint)
  const refreshEnvCmd = probe?.missing_command?.refresh_command
  const authMeta = authRecoveryMeta(item, nodeOs, execAllowed)
  const primaryAction = reason
    ? attentionActionFor(item, reason, {
        canInstall,
        canUpgrade: !upgradeDisabled,
        canExec: execAllowed,
        hasAdapterInstallCommand: !!adapterCliCmd,
      })
    : null

  const versionSummary = probe
    ? [
        probe.version ? `CLI ${probe.version}` : "",
        probe.adapter_version ? `ACP ${probe.adapter_version}` : "",
      ].filter(Boolean).join(" · ")
    : ""

  const degradedCopy = (() => {
    if (!reason) return ""
    if (reason === "authentication_required") {
      if (authMeta.supportsDeviceFlow) return t("devices:harness.degraded.authDeviceFlow")
      if (authMeta.keychainApplies) return t("devices:harness.degraded.authMacos", { cmd: authMeta.manualCommand ?? "" })
      return t("devices:harness.degraded.authOtherOs", { cmd: authMeta.manualCommand ?? "" })
    }
    if (reason === "adapter_package_missing") {
      const pkg = probe?.missing_command?.adapter_package
      if (pkg) return t("devices:harness.degraded.adapter_package_missing_pkg", { name: item.name, pkg })
      const cmd = probe?.missing_command?.command
      if (cmd) return t("devices:harness.degraded.adapter_package_missing_cmd", { name: item.name, cmd })
      return t("devices:harness.degraded.adapter_package_missing", { name: item.name })
    }
    return t(`devices:harness.degraded.${reason}`)
  })()

  return (
    <div
      className="harness-tool-row"
      data-node-harness-id={item.id}
      data-node-harness-state={state}
      data-attention-row={managedBroken ? "true" : undefined}
      data-attention-tone={managedBroken && reason !== "authentication_required" ? "bad" : undefined}
      data-harness-update={update?.harness ?? undefined}
    >
      <div className="flex flex-wrap items-center gap-2.5">
        <HarnessMark harness={item.id} className="size-4 shrink-0" />
        <span className="type-callout font-medium text-foreground">{item.name}</span>
        {isDisabled ? (
          <Badge tone="neutral" size="sm">{t("devices:harness.state.disabled")}</Badge>
        ) : probe?.available && !reason ? (
          <Badge tone="success" size="sm" dot={!stale}>{t("devices:harness.state.ready")}</Badge>
        ) : reason ? (
          <Badge tone={reason === "authentication_required" || reason === "version_outdated" ? "warning" : "danger"} size="sm">
            {t(`devices:harness.reasonBadge.${reason}`)}
          </Badge>
        ) : probe?.installed === false ? (
          <Badge tone="neutral" size="sm">{t("devices:tools.notInstalled")}</Badge>
        ) : null}

        {probe && probe.sessions_30d > 0 && (
          <span className="type-footnote tabular-nums text-muted-foreground">
            {t("devices:card.sessions30d", { count: probe.sessions_30d })}
          </span>
        )}

        {st.owner && probe && (
          <div className="ml-auto flex shrink-0 items-center gap-2">
            {canUndo && (
              <Button size="xs" variant="outline" disabled={stateBusy} onClick={() => onSetState("auto")} data-harness-undo={item.id}>
                {t("devices:harness.action.undoStop")}
              </Button>
            )}
            {isDisabled ? (
              <Button size="xs" variant="outline" disabled={stateBusy} onClick={() => onSetState("enabled")} data-harness-enable={item.id}>
                {t("devices:harness.action.enable")}
              </Button>
            ) : takeover === "managed" ? (
              <Button size="xs" variant="ghost" disabled={stateBusy} onClick={() => onSetState("disabled")} data-harness-disable={item.id}>
                {t("devices:harness.action.disable")}
              </Button>
            ) : probe.available ? (
              <Button size="xs" variant="outline" disabled={stateBusy} onClick={() => onSetState("enabled")} data-harness-enable={item.id}>
                {t("devices:harness.action.pinInUse")}
              </Button>
            ) : null}
          </div>
        )}
      </div>

      {/* Concise 2-line model summary */}
      {!isDisabled && probe && ((!stale && probe.available) || servingBots.length > 0) && (
        <div className="flex flex-col gap-1 pl-6 type-footnote" data-node-harness-models>
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-muted-foreground">
            <span>{t("devices:harness.servingLine")}</span>
            {servingBots.length > 0 ? (
              servingBots.map((bot) => (
                <span key={bot.bot_id} className="inline-flex items-center gap-1.5 text-foreground">
                  <ActorAvatar actorId={bot.bot_id} name={bot.name} size={16} tooltip={false} />
                  <span>{bot.name}</span>
                  <span className="font-mono text-[11.5px] text-muted-foreground">
                    {bot.follows_default || !bot.model ? t("devices:dispatch.followsDefault") : bot.model}
                  </span>
                </span>
              ))
            ) : (
              <span>{t("devices:harness.noServingBots")}</span>
            )}
          </div>
          {!stale && probe.available && (defaultModel || models.length > 0) && (
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-muted-foreground">
              <span>{t("devices:harness.localDefaultLine")}</span>
              {defaultModel && (
                <code className="font-mono text-foreground" data-harness-default-model={defaultModel}>
                  {defaultModel}
                </code>
              )}
              {defaultSourceLabel && (
                <span data-harness-default-source={probe.default_model_source}>
                  {t("devices:harness.sourceWrap", { source: defaultSourceLabel })}
                </span>
              )}
              {models.length > 0 && (
                <button
                  type="button"
                  className="devices-link ml-1"
                  onClick={onOpenDrawer}
                  data-harness-models-toggle
                >
                  {t("devices:harness.allModels", { count: models.length })}
                </button>
              )}
            </div>
          )}
        </div>
      )}

      {/* Degraded recovery block (OS-accurate auth + one-step Device Flow + missing command diagnostics) */}
      {(() => {
        const showedExecDeniedInDegraded =
          !isDisabled &&
          !!reason &&
          !execAllowed &&
          !v.local &&
          (reason === "install_failed" || reason === "adapter_missing" || reason === "adapter_package_missing")
        return (
          <>
            {!isDisabled && reason && (
              <div className="flex flex-col gap-2 pl-6" data-node-harness-degraded={reason} data-node-harness-reason={reason}>
                <p className="type-footnote text-foreground/90">{degradedCopy}</p>
                {installing && (
                  <p className="type-footnote text-muted-foreground" role="status" data-harness-installing-status>
                    {t(pendingInstall && localRuntime?.setup?.state !== "installing" ? "shell:runtimeSetup.requesting" : "shell:runtimeSetup.polling")}
                  </p>
                )}
                {restart && (
                  <p className="type-callout text-attention" role="status" data-harness-restart>
                    {t("shell:runtimeSetup.restart")}
                  </p>
                )}
                {probe?.missing_command && (
                  <div className="flex flex-col gap-1 rounded-lg bg-muted/45 px-3 py-2 type-footnote" data-node-harness-missing-command data-missing-command-kind={probe.missing_command.kind}>
                    {probe.missing_command.cli_service_path && (
                      <div>
                        <span className="text-muted-foreground">{t("devices:harness.missingCommand.cliDetected")}: </span>
                        <code className="break-all font-mono text-foreground" data-missing-command-cli-path>{probe.missing_command.cli_service_path}</code>
                      </div>
                    )}
                    {probe.missing_command.adapter_package && (
                      <div>
                        <span className="text-muted-foreground">{t("devices:harness.missingCommand.adapterPackage")}: </span>
                        <code className="break-all font-mono text-foreground" data-missing-command-adapter-pkg>{probe.missing_command.adapter_package}</code>
                      </div>
                    )}
                    {probe.missing_command.kind === "adapter_package_missing" && adapterCliCmd && (
                      <div>
                        <span className="text-muted-foreground">{t("devices:harness.missingCommand.installCli")}: </span>
                        <code className="break-all font-mono text-foreground" data-missing-command-install-cli>{adapterCliCmd}</code>
                      </div>
                    )}
                    {probe.missing_command.login_shell_path && (
                      <div>
                        <span className="text-muted-foreground">{t("devices:harness.missingCommand.loginShellFound")}: </span>
                        <code className="break-all font-mono text-foreground" data-missing-command-login-path>{probe.missing_command.login_shell_path}</code>
                      </div>
                    )}
                    {probe.missing_command.service_path != null && (
                      <div>
                        <span className="text-muted-foreground">{t("devices:harness.missingCommand.servicePath")}: </span>
                        <code className="break-all font-mono text-foreground/90" data-missing-command-service-path>{probe.missing_command.service_path || t("devices:harness.missingCommand.emptyPath")}</code>
                      </div>
                    )}
                    {probe.missing_command.kind !== "adapter_package_missing" && refreshEnvCmd && (
                      <div>
                        <code className="break-all font-mono text-foreground" data-missing-command-refresh>{refreshEnvCmd}</code>
                      </div>
                    )}
                  </div>
                )}
                {showedExecDeniedInDegraded && (
                  <ExecDeniedNotice local={v.local} context="install" onOpenTab={onOpenTab} />
                )}

                <div className="flex flex-wrap items-center gap-2">
                  {primaryAction === "login_device_flow" ? (
                    <>
                      <Button size="sm" onClick={onStartLogin} data-harness-attention-action="login_device_flow">
                        <KeyRoundIcon />
                        {t("devices:harness.action.oneStepLogin")}
                      </Button>
                      <Button size="sm" variant="outline" disabled={busy || !v.linked} onClick={onRefresh} data-harness-attention-action="refresh">
                        {busy ? <Spinner /> : <RefreshCwIcon />}
                        {t("devices:harness.refresh")}
                      </Button>
                    </>
                  ) : primaryAction === "copy_login_command" && authMeta.manualCommand ? (
                    <>
                      <Button size="sm" onClick={() => void copyCommand(authMeta.manualCommand!, "login")} data-harness-attention-action="copy_login_command">
                        {copiedKey === "login" ? <CheckIcon /> : <CopyIcon />}
                        {t(copiedKey === "login" ? "devices:harness.action.copiedInstall" : "devices:harness.action.copyLogin")}
                      </Button>
                      <code className="font-mono text-xs text-muted-foreground" data-harness-manual-login-cmd>{authMeta.manualCommand}</code>
                      <Button size="sm" variant="outline" disabled={busy || !v.linked} onClick={onRefresh} data-harness-attention-action="refresh">
                        {busy ? <Spinner /> : <RefreshCwIcon />}
                        {t("devices:harness.refresh")}
                      </Button>
                    </>
                  ) : primaryAction === "copy_refresh_env" && refreshEnvCmd ? (
                    <>
                      <Button size="sm" onClick={() => void copyCommand(refreshEnvCmd, "refresh")} data-harness-attention-action="copy_refresh_env" data-harness-refresh-env-copy={item.id}>
                        {copiedKey === "refresh" ? <CheckIcon /> : <CopyIcon />}
                        {t(copiedKey === "refresh" ? "devices:harness.action.copiedRefreshEnv" : "devices:harness.action.copyRefreshEnv")}
                      </Button>
                      <Button size="sm" variant="outline" disabled={busy || !v.linked} onClick={onRefresh} data-harness-attention-action="refresh">
                        {busy ? <Spinner /> : <RefreshCwIcon />}
                        {t("devices:harness.refresh")}
                      </Button>
                    </>
                  ) : primaryAction === "copy_adapter_install" && adapterCliCmd ? (
                    <>
                      <Button size="sm" onClick={() => void copyCommand(adapterCliCmd, "install")} data-harness-attention-action="copy_adapter_install" data-harness-install-copy={item.id}>
                        {copiedKey === "install" ? <CheckIcon /> : <CopyIcon />}
                        {t(copiedKey === "install" ? "devices:harness.action.copiedInstall" : "devices:harness.action.copyInstall")}
                      </Button>
                      <Button size="sm" variant="outline" disabled={busy || !v.linked} onClick={onRefresh} data-harness-attention-action="refresh">
                        {busy ? <Spinner /> : <RefreshCwIcon />}
                        {t("devices:harness.refresh")}
                      </Button>
                    </>
                  ) : primaryAction === "upgrade" && update && updates ? (
                    <Button size="sm" disabled={upgradeDisabled} onClick={() => void updates.upgrade(update, receiptStatus(receipt) === "unknown")} data-harness-attention-action="upgrade" data-harness-upgrade={item.id}>
                      <DownloadIcon />
                      {t("devices:harnessUpdates.upgrade")}
                    </Button>
                  ) : primaryAction === "install" || primaryAction === "retry_install" ? (
                    <Button size="sm" disabled={installing || !canInstall} onClick={onInstall} data-harness-attention-action={primaryAction} data-harness-install={item.id}>
                      {installing ? <Spinner /> : <DownloadIcon />}
                      {t(installing ? "devices:harness.action.installing" : primaryAction === "retry_install" ? "devices:harness.action.retryInstall" : "devices:harness.action.installAdapter")}
                    </Button>
                  ) : (
                    <Button size="sm" variant="outline" disabled={busy || !v.linked} onClick={onRefresh} data-harness-attention-action="refresh">
                      {busy ? <Spinner /> : <RefreshCwIcon />}
                      {t("devices:harness.refresh")}
                    </Button>
                  )}
                  {installCmd && reason === "adapter_missing" && primaryAction !== "install" && (
                    <Button size="sm" variant="ghost" onClick={() => void copyCommand(installCmd, "install")} data-harness-install-copy={item.id}>
                      {copiedKey === "install" ? <CheckIcon /> : <CopyIcon />}
                      {t(copiedKey === "install" ? "devices:harness.action.copiedInstall" : "devices:harness.action.copyInstall")}
                    </Button>
                  )}
                </div>
              </div>
            )}

            {/* Install prompt when collapsed / uninstalled & auto-installable */}
            {!isDisabled && !reason && probe?.installed === false && (canInstall || installCmd) && (
              <div className="flex flex-wrap items-center gap-2 pl-6 type-footnote text-muted-foreground">
                <span>{installCmd ? t("devices:harness.notInstalledHint", { cmd: installCmd }) : t("devices:harness.notInstalledDesc")}</span>
                {canInstall ? (
                  <Button size="xs" variant="outline" disabled={installing} onClick={onInstall} data-harness-install={item.id}>
                    {installing ? <Spinner /> : <DownloadIcon />}
                    {t(installing ? "devices:harness.action.installing" : "devices:harness.action.install")}
                  </Button>
                ) : installCmd ? (
                  <Button size="xs" variant="ghost" onClick={() => void copyCommand(installCmd, "install")} data-harness-install-copy={item.id}>
                    {copiedKey === "install" ? <CheckIcon /> : <CopyIcon />}
                    {t(copiedKey === "install" ? "devices:harness.action.copiedInstall" : "devices:harness.action.copyInstall")}
                  </Button>
                ) : null}
              </div>
            )}

            {/* Upgrade banner (gated by Bug #1 + Bug #2) */}
            {!isDisabled && update && updates && (
              <div className="pl-6">
                <HarnessUpgradeBanner
                  h={update}
                  receipt={receipt}
                  finishedAtMs={updates.finishedAt[item.id] ?? null}
                  autoFailed={autoFailed}
                  requesting={updates.requesting === item.id || updates.requesting === "__all__"}
                  disabled={upgradeDisabled}
                  retry={!!updates.data?.retryable_unknown?.includes(item.id)}
                  showButton={primaryAction !== "upgrade"}
                  suppressExecDenied={showedExecDeniedInDegraded}
                  local={v.local}
                  onOpenTab={onOpenTab}
                  upgrade={(retry) => void updates.upgrade(update, retry)}
                />
              </div>
            )}
          </>
        )
      })()}

      {/* Technical details (CLI vs ACP versions, component paths, capabilities, error details, auto-upgrade override) */}
      {(versionSummary || probe?.error || probe?.setup?.reason || probe?.setup?.help || update || localRuntime || (probe?.setup?.components.length ?? 0) > 0 || ((stale || !probe?.available) && models.length > 0)) && (
        <details className="pl-6 type-footnote text-muted-foreground" data-node-harness-details>
          <summary className="cursor-pointer py-0.5 hover:text-foreground">
            {t("devices:harness.details")}
          </summary>
          <div className="mt-2 flex flex-col gap-3 border-t border-border/60 pt-2.5">
            {versionSummary && (
              <div className="font-mono text-foreground/90" data-node-harness-versions>{versionSummary}</div>
            )}
            {(probe?.error || probe?.setup?.reason || probe?.setup?.help) && (
              <div className="flex flex-col gap-1 break-words whitespace-pre-wrap">
                {probe?.setup?.reason && <p>{probe.setup.reason}</p>}
                {probe?.setup?.help && !(probe?.available && probe.setup?.state === "ready") && <p>{probe.setup.help}</p>}
                {probe?.error && <p className="text-attention" data-node-harness-error>{probe.error}</p>}
              </div>
            )}
            {probe?.setup?.components && probe.setup.components.length > 0 && (
              <ComponentEvidenceList components={probe.setup.components} />
            )}
            {localRuntime && (
              <LocalRuntimeDetails rt={localRuntime} />
            )}
            {update && updates && (
              <HarnessUpgradeDetails
                h={update}
                receipt={receipt}
                policy={policy}
                requesting={updates.requesting === item.id}
                disabled={upgradeDisabled}
                savingAuto={updates.savingAuto === item.id || updates.savingAuto === "__node__"}
                canEditAuto={st.owner}
                onSelfUpdate={() => void updates.upgrade(update, false)}
                onAutoMode={(mode) => void updates.setHarnessAutoUpgrade(item.id, mode)}
              />
            )}
            {(stale || !probe?.available) && models.length > 0 && (
              <div className="flex flex-col gap-1" data-node-harness-reported-models>
                <span>{t("devices:harness.reportedModels")}</span>
                <span className="font-mono text-foreground">{models.slice(0, 6).join(", ")}{models.length > 6 ? ` (+${models.length - 6})` : ""}</span>
              </div>
            )}
          </div>
        </details>
      )}
    </div>
  )
}

function ComponentEvidenceList({ components }: { components: NonNullable<RNodeHarness["setup"]>["components"] }) {
  const t = useT()
  return (
    <div className="flex flex-col gap-2">
      <span className="font-medium text-foreground">{t("shell:runtimeSetup.components")}</span>
      {components.map((c) => (
        <div key={c.id} className="flex min-w-0 flex-col gap-0.5" data-node-harness-component={c.id}>
          <span className="flex flex-wrap items-center gap-1.5">
            <span className="font-medium text-foreground">{c.name}</span>
            <Badge
              tone={c.status === "installed" ? "success" : c.status === "unknown" ? "neutral" : "warning"}
              data-component-status={c.status}
            >
              {t(
                c.status === "installed"
                  ? "shell:runtimeSetup.installed"
                  : c.status === "unknown"
                    ? "shell:runtimeSetup.componentUnknown"
                    : "shell:runtimeSetup.state.not_installed",
              )}
            </Badge>
            <span className="font-mono text-muted-foreground">{c.version || "—"}</span>
          </span>
          {c.package && <span className="break-all font-mono">{c.package}</span>}
          {c.path && (
            <p className="break-all" data-component-target>
              {t("shell:runtimeSetup.componentTarget")} <span className="font-mono">{c.path}</span>
            </p>
          )}
          {c.status === "unknown" && (
            <p className="break-words" data-component-evidence>{t("shell:runtimeSetup.componentUnknownHelp")}</p>
          )}
          {c.detected && (
            <div className="flex min-w-0 flex-col gap-0.5" data-component-detected>
              <span className="break-words">{t("shell:runtimeSetup.otherInstallation")}</span>
              <span className="break-all font-mono">
                {c.detected.path}
                {c.detected.version ? ` (${c.detected.version})` : ""}
              </span>
              {c.status !== "installed" && (
                <span className="break-words">{t("shell:runtimeSetup.targetIncomplete")}</span>
              )}
            </div>
          )}
        </div>
      ))}
    </div>
  )
}

function LocalRuntimeDetails({ rt }: { rt: RRuntime }) {
  const t = useT()
  const caps = rt.caps
  const capChips = caps
    ? ([
        ["sessions", caps.sessions],
        ["judge", caps.jobs],
        ["images", caps.images],
        ["resume", caps.resume],
        ["history", caps.history],
      ] as const)
        .filter(([, on]) => on)
        .map(([k]) => t(`shell:devices.harness.cap.${k}`))
    : []
  const modeChips = (rt.modes ?? []).map((m) => t(`shell:devices.harness.mode.${m}`, { defaultValue: m }))
  const chips = [...capChips, ...modeChips]

  return (
    <div className="flex min-w-0 flex-col gap-1">
      <span>{t(rt.custom ? "shell:devices.harness.custom" : "shell:devices.harness.builtin")}</span>
      {rt.auth && rt.auth.length > 0 && (
        <span data-node-harness-auth>
          {t("shell:devices.harness.auth", { methods: rt.auth.map((a) => a.name).join(t("shell:list.sep")) })}
        </span>
      )}
      {rt.note && <span className="break-words whitespace-pre-wrap">{rt.note}</span>}
      {rt.path && <span className="break-all font-mono">{rt.path}</span>}
      {chips.length > 0 && (
        <span className="mt-0.5 flex flex-wrap gap-1" data-node-harness-caps>
          {chips.map((c) => <Badge key={c}>{c}</Badge>)}
        </span>
      )}
    </div>
  )
}
