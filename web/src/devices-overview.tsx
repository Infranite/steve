/* Devices · Home (#/devices & #/devices/tools):
 * 1) Single-line urgent "需要处理" bar (affected active tools / blocked paths only; zero L0 jargon),
 * 2) Merged 4-column tabular-nums KPI strip (with affectUI NumberTicker),
 * 3) SegmentedControl switching "按机器" / "按工具",
 * 4) Machine cards (2-line) or Cross-Node Tools view,
 * 5) Unified "维护与自动记录" timeline + connection map. */
import { useEffect, useState, type ReactNode } from "react"
import { ActivityIcon, ArrowUpCircleIcon, CpuIcon, MessageCircleIcon, RotateCcwIcon, ShieldAlertIcon, WifiOffIcon } from "lucide-react"
import { useT } from "@/i18n"
import { Button } from "@/components/ui/button"
import { NumberTicker } from "@/components/affect/number-ticker"
import { SegmentedControl, type SegmentOption } from "@/components/affect/segmented-control-clean"
import { go, openSheet } from "@/ui"
import { api } from "@/api"
import { overallStatus, sortedWarnings, warningText } from "@/health"
import { deviceWorkEvidence, st, toast, useStore } from "@/store"
import { nodeStatus, statusText, offlineReason, type NodeView } from "@/device-model"
import { mapClients } from "@/device-map-model"
import { useDevices } from "@/devices-data"
import { deviceGroups } from "@/devices-work"
import { DeviceMap } from "@/devices-map"
import { NodesGrid, nodeHref } from "@/devices-nodes"
import { DevicesToolsView } from "@/devices-tools"
import { MaintenanceLogSection } from "@/devices-maintenance-log"
import { effectiveTakeover } from "@/harness-update-status"
import { collectFleetAttentionItems, type NodeTab } from "@/node-detail-model"
import { cn } from "cn"

const ATTENTION_ROWS = 4

export type Perspective = "machines" | "tools"

type Row = { key: string; tone: "bad" | "warn"; icon: typeof ShieldAlertIcon; text: ReactNode; actions: ReactNode }

export function OverviewTab({ initialPerspective = "machines" }: { initialPerspective?: Perspective }) {
  const t = useT(), { views, harnesses, harnessesError, hubVersion, access, health, reloadNodes, reloadHarnesses } = useDevices()
  useStore()
  const [perspective, setPerspective] = useState<Perspective>(initialPerspective)
  useEffect(() => { setPerspective(initialPerspective) }, [initialPerspective])
  const [all, setAll] = useState(false), [busy, setBusy] = useState("")
  const live = views.filter((v) => v.state !== "revoked" && !v.autoArchived)

  const open = (v: NodeView, label = t("devices:attn.open"), tab?: NodeTab) => (
    <Button size="xs" variant="outline" onClick={() => go(nodeHref(v.id, tab))} data-attention-open={v.id}>
      {label}
    </Button>
  )
  const upgrade = async (v: NodeView) => {
    setBusy(v.id)
    try {
      await api.upgradeNode(v.id)
      toast(t("devices:attn.upgradeStarted", { name: v.name }))
      reloadNodes()
    } catch (e) {
      toast((e as Error).message)
    } finally {
      setBusy("")
    }
  }

  const attentionByDevice: Record<string, number> = {}
  if (deviceWorkEvidence().loaded) {
    for (const v of live) {
      if (v.device) attentionByDevice[v.device.id] = deviceGroups(v.device.id).attention.length
    }
  }

  const fleetItems = collectFleetAttentionItems(live, {
    hubVersion,
    harnesses,
    harnessesError,
    attentionByDevice,
    canConfirm: st.owner,
    canUpgrade: st.owner,
  })

  const rows: Row[] = fleetItems.map((item) => {
    const v = item.node
    const name = v.local ? t("devices:map.localNode") : v.name
    switch (item.kind) {
      case "pending":
        return {
          key: `${v.id}:pending`,
          tone: "warn",
          icon: ShieldAlertIcon,
          text: t("devices:attn.pending", { name }),
          actions: st.owner
            ? <Button size="xs" onClick={() => openSheet("addDevice", { kind: "node", node: v.id })} data-attention-confirm={v.id}>{t("devices:attn.confirm")}</Button>
            : open(v, t("devices:attn.open"), "settings"),
        }
      case "upgradeFailed":
        return {
          key: `${v.id}:upgradeFailed`,
          tone: "bad",
          icon: RotateCcwIcon,
          text: t("devices:attn.failed", { name, to: item.version ?? "", from: item.from ?? "" }),
          actions: open(v, t("devices:attn.why"), "settings"),
        }
      case "offline":
        return {
          key: `${v.id}:offline`,
          tone: "bad",
          icon: WifiOffIcon,
          text: (
            <>
              {t("devices:attn.nodeStatus", { name, status: statusText(nodeStatus(v)) })}
              {offlineReason(v) && <span className="text-muted-foreground">{t("devices:attn.reason", { why: offlineReason(v) })}</span>}
            </>
          ),
          actions: open(v, t("devices:attn.open"), "settings"),
        }
      case "upgradeRequired": {
        const canRemote = !v.local && item.protocolOlder !== "hub" && st.owner && !!v.node?.upgrade?.can
        return {
          key: `${v.id}:upgradeRequired`,
          tone: "bad",
          icon: ArrowUpCircleIcon,
          text: item.protocolOlder === "hub"
            ? t("devices:attn.upgradeRequiredHub", { name, from: item.from ?? "?", to: item.version || "?" })
            : item.from && item.version
              ? t("devices:attn.upgradeRequired", { name, from: item.from, to: item.version })
              : t("devices:attn.upgradeRequiredUnknown", { name }),
          actions: canRemote
            ? <Button size="xs" disabled={busy === v.id} onClick={() => void upgrade(v)} data-attention-upgrade={v.id}>{t("devices:upgrade.nodeAction")}</Button>
            : open(v, t("devices:attn.open"), "settings"),
        }
      }
      case "sessionsWaiting":
        return {
          key: `${v.id}:ask`,
          tone: "warn",
          icon: MessageCircleIcon,
          text: t("devices:attn.ask", { name, count: item.count ?? 0 }),
          actions: <Button size="xs" variant="outline" onClick={() => go(nodeHref(v.id, "overview"))} data-attention-ask={v.id}>{t("devices:attn.answer")}</Button>,
        }
      case "harnessAuth":
      case "harnessBroken":
      case "harnessAutoUpgradeFailed":
      case "harnessProbeFailed":
      case "harnessUpdatesAvailable": {
        const tools = (item.names ?? []).join(" · ")
        const msg = item.kind === "harnessAuth"
          ? t("devices:attn.harnessAuth", { name, tools })
          : item.kind === "harnessAutoUpgradeFailed"
            ? t("devices:attn.harnessAutoUpgradeFailed", { name, tools })
            : item.kind === "harnessProbeFailed"
              ? t("devices:attn.harnessProbeFailed", { name })
              : item.kind === "harnessUpdatesAvailable"
                ? t("devices:attn.harnessUpdates", { name, tools })
                : t("devices:attn.harnessBroken", { name, tools })
        return {
          key: `${v.id}:${item.kind}:${item.harnessId ?? "all"}`,
          tone: item.tone === "bad" ? "bad" : "warn",
          icon: CpuIcon,
          text: msg,
          actions: item.command === "refreshHarnesses"
            ? <Button size="xs" variant="outline" onClick={() => void reloadHarnesses()} data-attention-open={v.id}>{t("devices:harness.refresh")}</Button>
            : open(v, t("devices:attn.open"), "harness"),
        }
      }
      default:
        return {
          key: `${v.id}:${item.kind}`,
          tone: "warn",
          icon: ShieldAlertIcon,
          text: item.kind === "fileAccess"
            ? t("devices:attn.fileAccess", { name })
            : t("devices:attn.unconfined", { name }),
          actions: open(v, t("devices:attn.open"), "settings"),
        }
    }
  })

  if (st.owner && health) {
    const healthWarns = sortedWarnings(health)
    if (healthWarns.length > 0) {
      const detail = warningText(healthWarns[0])
      rows.push({
        key: "system-health",
        tone: overallStatus(health) === "critical" ? "bad" : "warn",
        icon: ActivityIcon,
        text: healthWarns.length === 1
          ? t("devices:attn.healthOne", { detail })
          : t("devices:attn.healthMany", { count: healthWarns.length, detail }),
        actions: <Button size="xs" variant="outline" onClick={() => go("#/devices/monitor")} data-attention-monitor>{t("devices:attn.viewMonitor")}</Button>,
      })
    }
  }

  const shown = all ? rows : rows.slice(0, ATTENTION_ROWS)
  const worst = rows.some((r) => r.tone === "bad")

  const counted = live.filter((v) => v.state !== "pending")
  const running = counted.reduce((n, v) => n + (v.linked ? v.running ?? 0 : 0), 0)
  const max = counted.reduce((n, v) => n + (v.linked ? v.max ?? 0 : 0), 0)
  const queued = counted.reduce((n, v) => n + (v.waiting ?? 0), 0)
  const online = counted.filter((v) => v.linked).length
  const totalSessions30d = counted.reduce((n, v) => n + (v.sessions30d ?? 0), 0)

  const readyToolIds = new Set<string>()
  const inUseToolIds = new Set<string>()
  for (const v of counted) {
    if (!v.linked) continue
    for (const h of harnesses?.[v.id]?.harnesses ?? []) {
      if (h.available === true) readyToolIds.add(h.id)
      if (effectiveTakeover(h) === "managed") inUseToolIds.add(h.id)
    }
  }
  const clients = mapClients(access, t("devices:clients.browserSession"))

  const switchPerspective = (next: Perspective) => {
    setPerspective(next)
    const targetHash = next === "tools" ? "#/devices/tools" : "#/devices"
    if (location.hash !== targetHash && (location.hash === "#/devices" || location.hash === "#/devices/tools")) {
      history.replaceState(null, "", location.pathname + location.search + targetHash)
    }
  }

  const perspectiveOptions: SegmentOption<Perspective>[] = [
    { value: "machines", label: t("devices:perspective.machines"), count: live.length || undefined, data: { "data-perspective": "machines" } },
    { value: "tools", label: t("devices:perspective.tools"), count: readyToolIds.size || undefined, data: { "data-perspective": "tools" } },
  ]

  return (
    <div className="flex min-w-0 flex-col gap-6" data-devices-overview>
      {rows.length > 0 && (
        <div
          className={cn(
            "flex flex-col overflow-hidden rounded-xl",
            worst
              ? "bg-destructive/6 shadow-[inset_0_0_0_1px_color-mix(in_srgb,var(--destructive)_24%,transparent)]"
              : "bg-attention/8 shadow-[inset_0_0_0_1px_color-mix(in_srgb,var(--attention)_28%,transparent)]",
          )}
          data-attention
        >
          {shown.map((r) => (
            <div
              key={r.key}
              className="flex min-h-11 flex-wrap items-center gap-x-3 gap-y-1.5 border-border/60 px-4 py-2.5 [&+&]:border-t"
              data-attention-row={r.key}
            >
              <r.icon className={cn("size-4 shrink-0", r.tone === "bad" ? "text-destructive" : "text-attention")} aria-hidden />
              <span className="min-w-0 flex-1 basis-48 type-callout text-pretty text-foreground">{r.text}</span>
              <span className="ml-auto flex shrink-0 items-center gap-2">{r.actions}</span>
            </div>
          ))}
          {rows.length > ATTENTION_ROWS && (
            <button
              type="button"
              className="border-t border-border/60 px-4 py-2 text-left type-footnote text-muted-foreground hover:text-foreground"
              onClick={() => setAll((x) => !x)}
              data-attention-more
            >
              {all ? t("devices:attn.less") : t("devices:attn.more", { count: rows.length - ATTENTION_ROWS })}
            </button>
          )}
        </div>
      )}

      {/* Non-duplicated 4-column tabular-nums summary strip */}
      <div className="devices-surface grid grid-cols-2 divide-y divide-border/70 md:grid-cols-4 md:divide-x md:divide-y-0" data-device-stats>
        <div className="flex min-w-0 flex-col gap-1 px-4 py-3.5" data-stat="sessions">
          <span className="type-footnote text-muted-foreground">{t("devices:stat.sessions")}</span>
          <span className="type-title tabular-nums text-foreground">
            <NumberTicker value={running} />
            {max ? <small className="ml-1 type-footnote font-normal text-muted-foreground">/ {max}</small> : null}
          </span>
          <span className="type-footnote tabular-nums text-muted-foreground">
            {queued > 0 ? <span className="text-attention">{t("devices:stat.queued", { n: queued })}</span> : t("devices:stat.noQueue")}
          </span>
        </div>

        <div className="flex min-w-0 flex-col gap-1 px-4 py-3.5" data-stat="nodes">
          <span className="type-footnote text-muted-foreground">{t("devices:stat.nodesOnline")}</span>
          <span className="type-title tabular-nums text-foreground">
            <NumberTicker value={online} />
            <small className="ml-1 type-footnote font-normal text-muted-foreground">/ {counted.length}</small>
          </span>
          <span className="type-footnote tabular-nums text-muted-foreground">
            {online < counted.length
              ? t("devices:stat.nodesOffline", { n: counted.length - online })
              : access
                ? t("devices:stat.clientsCompact", { online: clients.online })
                : t("devices:stat.allOnline")}
          </span>
        </div>

        <div className="flex min-w-0 flex-col gap-1 px-4 py-3.5" data-stat="tools">
          <span className="type-footnote text-muted-foreground">{t("devices:stat.toolsReady")}</span>
          <span className="type-title tabular-nums text-foreground">
            <NumberTicker value={readyToolIds.size} />
          </span>
          <span className="type-footnote tabular-nums text-muted-foreground">
            {inUseToolIds.size > 0
              ? t("devices:stat.toolsInUse", { n: inUseToolIds.size })
              : t("devices:stat.toolsNoneInUse")}
          </span>
        </div>

        <div className="flex min-w-0 flex-col gap-1 px-4 py-3.5" data-stat="sessions30d">
          <span className="type-footnote text-muted-foreground">{t("devices:stat.sessions30d")}</span>
          <span className="type-title tabular-nums text-foreground">
            <NumberTicker value={totalSessions30d} />
          </span>
          <span className="type-footnote tabular-nums text-muted-foreground">
            {hubVersion ? t("devices:stat.hubVersion", { version: hubVersion }) : "—"}
          </span>
        </div>
      </div>

      {/* Perspective switcher: By Machine / By Tool */}
      <div className="flex flex-col gap-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <SegmentedControl
            kind="tabs"
            variant="tray"
            size="sm"
            aria-label={t("devices:perspective.label")}
            value={perspective}
            onChange={switchPerspective}
            data={{ "data-perspective-switch": "" }}
            options={perspectiveOptions}
          />
        </div>
        {perspective === "tools" ? <DevicesToolsView /> : <NodesGrid />}
      </div>

      <MaintenanceLogSection compact />
      <DeviceMap />
    </div>
  )
}
