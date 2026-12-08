/* Device settings panes mounted inside Settings: My devices (#/settings/mydevices), Node detail
 * (#/settings/mydevices/nodes/<id>[/<tab>]), Hub devices (#/settings/devices), and Health (#/settings/health). */
import { useState, type ReactNode } from "react"
import { ActivityIcon, ArrowUpCircleIcon, CpuIcon, LoaderIcon, MessageCircleIcon, RotateCcwIcon, ShieldAlertIcon, WifiOffIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { SegmentedControl, type SegmentOption } from "@/components/affect/segmented-control-clean"
import { go, openSheet } from "@/ui"
import { api } from "@/api"
import { useT } from "@/i18n"
import { longDur } from "@/i18n/format"
import { useNow } from "@/lib/use-now"
import { overallStatus, sortedWarnings, warningText } from "@/health"
import { deviceWorkEvidence, st, toast, useStore } from "@/store"
import { localDrainLongWait, nodeStatus, offlineReason, statusText, type NodeView } from "@/device-model"
import { DevicesProvider, useDevices } from "@/devices-data"
import { HubTab } from "@/devices-hub"
import { NodesGrid } from "@/devices-nodes"
import { ClientsTab } from "@/devices-clients"
import { MonitorTab } from "@/devices-monitor"
import { NodePage } from "@/devices-node"
import { DevicesToolsView } from "@/devices-tools"
import { MaintenanceLogSection } from "@/devices-maintenance-log"
import { deviceGroups } from "@/devices-work"
import { collectFleetAttentionItems, nodeHref, parseNodeTab, type NodeTab } from "@/node-detail-model"
import { PasskeysSection } from "@/vault/settings"
import { cn } from "cn"
import "./devices.css"

type Perspective = "machines" | "tools"
type AttentionRow = {
  key: string
  tone: "bad" | "warn" | "info"
  icon: typeof ShieldAlertIcon
  text: ReactNode
  actions: ReactNode
}

const ATTENTION_ROWS = 4

function MyDevicesPaneBody({ focus }: { focus?: string }) {
  const t = useT()
  const { views, hubVersion, harnesses, harnessesError, health, reloadNodes, reloadHarnesses } = useDevices()
  useStore()
  const [perspective, setPerspective] = useState<Perspective>("machines")
  const [allAttention, setAllAttention] = useState(false)
  const [busy, setBusy] = useState("")

  const live = views.filter((v) => v.state !== "revoked" && !v.autoArchived)
  const anyLocalDraining = live.some((v) => v.local && !!v.localUpdating && !v.localUpdating.switching && v.localUpdating.running > 0)
  const now = useNow(anyLocalDraining)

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
  const switchLocalNow = async (v: NodeView) => {
    setBusy(v.id)
    try {
      await api.switchNodeUpgrade(v.id)
      toast(t("devices:upgrade.switching"))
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
    canSwitchLocal: st.owner,
    now,
  })

  const attentionRows: AttentionRow[] = fleetItems.map((item) => {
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
      case "upgradeFailed": {
        const key = item.rolledBack
          ? "devices:attn.failed"
          : item.failureStep === "staging"
            ? "devices:attn.failedStaging"
            : "devices:attn.failedNoSwitch"
        return {
          key: `${v.id}:upgradeFailed`,
          tone: "bad",
          icon: RotateCcwIcon,
          text: t(key, { name, to: item.version ?? "", from: item.from ?? "" }),
          actions: open(v, t("devices:attn.why"), "settings"),
        }
      }
      case "offline":
        return {
          key: `${v.id}:offline`,
          tone: "bad",
          icon: WifiOffIcon,
          text: (
            <>
              {t("devices:attn.nodeStatus", { name, status: statusText(nodeStatus(v, hubVersion), now) })}
              {offlineReason(v) && <span className="text-muted-foreground">{t("devices:attn.reason", { why: offlineReason(v) })}</span>}
            </>
          ),
          actions: open(v, t("devices:attn.open"), "settings"),
        }
      case "upgradeRunning": {
        const u = v.localUpdating
        if (item.local && u) {
          const to = u.to_version || v.hubVersion || hubVersion || "?"
          const longWait = localDrainLongWait(u, now)
          const waited = u.draining_since != null ? longDur(Math.max(0, now - u.draining_since)) : null
          return {
            key: `${v.id}:upgradeRunning`,
            tone: longWait ? "warn" : "info",
            icon: LoaderIcon,
            text: u.switching || u.running <= 0
              ? t("devices:attn.localSwitching", { name, to })
              : longWait && waited
                ? t("devices:attn.localDrainingLong", { name, to, count: u.running, time: waited })
                : t("devices:attn.localDraining", { name, to, count: u.running }),
            actions: (
              <>
                {open(v, t("devices:attn.open"), "settings")}
                {st.owner && !u.switching && u.running > 0 && (
                  <Button
                    size="xs"
                    variant="outline"
                    className="text-destructive"
                    disabled={busy === v.id}
                    onClick={() => void switchLocalNow(v)}
                    data-attention-switch-local
                  >
                    {t("devices:upgrade.switchNow", { count: u.running })}
                  </Button>
                )}
              </>
            ),
          }
        }
        return {
          key: `${v.id}:upgradeRunning`,
          tone: "info",
          icon: LoaderIcon,
          text: t("devices:attn.nodeStatus", { name, status: statusText(nodeStatus(v, hubVersion), now) }),
          actions: open(v, t("devices:attn.open"), "settings"),
        }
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
      attentionRows.push({
        key: "system-health",
        tone: overallStatus(health) === "critical" ? "bad" : "warn",
        icon: ActivityIcon,
        text: healthWarns.length === 1
          ? t("devices:attn.healthOne", { detail })
          : t("devices:attn.healthMany", { count: healthWarns.length, detail }),
        actions: <Button size="xs" variant="outline" onClick={() => go("#/settings/health")} data-attention-monitor>{t("devices:attn.viewMonitor")}</Button>,
      })
    }
  }

  const shownAttention = allAttention ? attentionRows : attentionRows.slice(0, ATTENTION_ROWS)
  const worstAttention = attentionRows.some((r) => r.tone === "bad")

  const readyToolIds = new Set<string>()
  for (const v of live) {
    if (v.state === "pending" || !v.linked) continue
    for (const h of harnesses?.[v.id]?.harnesses ?? []) {
      if (h.available === true) readyToolIds.add(h.id)
    }
  }
  const options: SegmentOption<Perspective>[] = [
    { value: "machines", label: t("devices:perspective.machines"), count: live.length || undefined, data: { "data-perspective": "machines" } },
    { value: "tools", label: t("devices:perspective.tools"), count: readyToolIds.size || undefined, data: { "data-perspective": "tools" } },
  ]
  return (
    <div className="device-page flex min-w-0 flex-col gap-6" data-my-devices-pane>
      {attentionRows.length > 0 && (
        <div
          className={cn(
            "flex flex-col overflow-hidden rounded-xl",
            worstAttention
              ? "bg-destructive/6 shadow-[inset_0_0_0_1px_color-mix(in_srgb,var(--destructive)_24%,transparent)]"
              : "bg-attention/8 shadow-[inset_0_0_0_1px_color-mix(in_srgb,var(--attention)_28%,transparent)]",
          )}
          data-attention
        >
          {shownAttention.map((r) => (
            <div
              key={r.key}
              className="flex min-h-11 flex-wrap items-center gap-x-3 gap-y-1.5 border-border/60 px-4 py-2.5 [&+&]:border-t"
              data-attention-row={r.key}
            >
              <r.icon
                className={cn(
                  "size-4 shrink-0",
                  r.tone === "bad" ? "text-destructive" : r.tone === "warn" ? "text-attention" : "text-muted-foreground",
                )}
                aria-hidden
              />
              <span className="min-w-0 flex-1 basis-48 type-callout text-pretty text-foreground">{r.text}</span>
              <span className="ml-auto flex shrink-0 items-center gap-2">{r.actions}</span>
            </div>
          ))}
          {attentionRows.length > ATTENTION_ROWS && (
            <button
              type="button"
              className="border-t border-border/60 px-4 py-2 text-left type-footnote text-muted-foreground hover:text-foreground"
              onClick={() => setAllAttention((x) => !x)}
              data-attention-more
            >
              {allAttention ? t("devices:attn.less") : t("devices:attn.more", { count: attentionRows.length - ATTENTION_ROWS })}
            </button>
          )}
        </div>
      )}

      <div className="flex flex-wrap items-center justify-between gap-3">
        <SegmentedControl
          kind="tabs"
          variant="tray"
          size="sm"
          aria-label={t("devices:perspective.label")}
          value={perspective}
          onChange={setPerspective}
          data={{ "data-perspective-switch": "" }}
          options={options}
        />
      </div>
      {perspective === "tools" ? (
        <DevicesToolsView hrefFor={nodeHref} />
      ) : (
        <div className="flex min-w-0 flex-col gap-8">
          <NodesGrid hrefFor={nodeHref} />
          <MaintenanceLogSection compact hrefFor={nodeHref} />
          <ClientsTab focus={focus} middleSlot={<PasskeysSection />} />
        </div>
      )}
    </div>
  )
}

/** 设置 · 我的 · 我的设备: L0 alerts (when any), Nodes, AI Tools, maintenance log, signed-in clients, passkeys, and tokens. */
export function MyDevicesSettingsPane({ focus }: { focus?: string }) {
  return (
    <DevicesProvider>
      <MyDevicesPaneBody focus={focus} />
    </DevicesProvider>
  )
}

/** 设置 · 我的 · 我的设备 › Node 详情, embedded in the Settings frame. */
export function MyDeviceNodeSettingsView({ id, tab }: { id: string; tab?: string }) {
  return (
    <DevicesProvider>
      <NodePage key={id} id={decodeURIComponent(id)} tab={parseNodeTab(tab)} />
    </DevicesProvider>
  )
}

/** 设置 · 这台 Hub · 设备 (Hub admin only): Hub metadata, all-members Node admin table, defaults, and sign-in methods. */
export function HubDevicesSettingsPane() {
  return (
    <DevicesProvider>
      <div className="device-page">
        <HubTab />
      </div>
    </DevicesProvider>
  )
}

/** 设置 · 这台 Hub · 运行状况 (Hub admin only): unified health overview, alerts, trends, matrices & auto-reclaim. */
export function HealthSettingsPane() {
  return (
    <DevicesProvider>
      <div className="device-page">
        <MonitorTab />
      </div>
    </DevicesProvider>
  )
}
