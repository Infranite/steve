import type { ReactNode } from "react"
import type { HealthAlertPrompt } from "@/gen/HealthAlertPrompt"
import { useT } from "@/i18n"
import { decisionView } from "@/data/sync"
import type { Wait } from "@/store"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"

const BYTES_PER_GIB = 1024 * 1024 * 1024

function fmtGiB(bytes: number): string {
  const gib = bytes / BYTES_PER_GIB
  return gib >= 100 ? gib.toFixed(0) : gib.toFixed(1)
}

function fmtAge(secs: number | undefined, t: ReturnType<typeof useT>): string | null {
  if (secs == null) return null
  if (secs < 60) return t("views:decision.healthAlert.ageSecs", { count: secs })
  const mins = Math.floor(secs / 60)
  if (mins < 60) return t("views:decision.healthAlert.ageMins", { count: mins })
  const hours = Math.floor(mins / 60)
  return t("views:decision.healthAlert.ageHours", { count: hours })
}

export function healthAlertHref(prompt: HealthAlertPrompt): { href: string; labelKey: string } {
  const d = prompt.detail
  switch (d.kind) {
    case "channel_inbound_silent":
    case "channel_disconnected":
    case "channel_outbound_failures":
      return { href: "#/settings/connections", labelKey: "views:decision.healthAlert.goConnections" }
    case "disk_low":
      return d.local
        ? { href: "#/settings/storage", labelKey: "views:decision.healthAlert.goDisk" }
        : {
            href: `#/settings/mydevices/nodes/${encodeURIComponent(d.node_id)}`,
            labelKey: "views:decision.healthAlert.goDevice",
          }
    case "node_outdated":
      return {
        href: d.local
          ? "#/settings/mydevices/nodes/local/settings"
          : `#/settings/mydevices/nodes/${encodeURIComponent(d.node_id)}`,
        labelKey: "views:decision.healthAlert.goDeviceUpgrade",
      }
    case "node_offline":
      return {
        href: `#/settings/mydevices/nodes/${encodeURIComponent(d.node_id)}`,
        labelKey: "views:decision.healthAlert.goDevice",
      }
    case "orphan_resources":
      return { href: "#/settings/health", labelKey: "views:decision.healthAlert.goMonitor" }
    case "plugin_credential":
      if (d.problem === "vault_unavailable") {
        return { href: "#/settings/vault", labelKey: "views:decision.healthAlert.goVault" }
      }
      if (d.scope === "connection") {
        return { href: "#/settings/connections", labelKey: "views:decision.healthAlert.goConnections" }
      }
      return { href: "#/settings/plugins", labelKey: "views:decision.healthAlert.goPlugins" }
  }
}

export function healthAlertCopy(
  prompt: HealthAlertPrompt,
  t: ReturnType<typeof useT>,
): { what: string; impact: string; fix: string } {
  const d = prompt.detail
  switch (d.kind) {
    case "channel_inbound_silent":
      return {
        what: t("views:decision.healthAlert.what.channelInboundSilent", {
          name: d.name,
          hours: d.silent_hours,
          threshold: d.threshold_hours,
        }),
        impact: t("views:decision.healthAlert.impact.channelInboundSilent"),
        fix: t("views:decision.healthAlert.fix.channelInboundSilent"),
      }
    case "channel_disconnected":
      return {
        what: d.last_error
          ? t("views:decision.healthAlert.what.channelDisconnectedError", {
              name: d.name,
              status: d.status,
              error: d.last_error,
            })
          : t("views:decision.healthAlert.what.channelDisconnected", {
              name: d.name,
              status: d.status,
            }),
        impact: t("views:decision.healthAlert.impact.channelDisconnected"),
        fix: t("views:decision.healthAlert.fix.channelDisconnected"),
      }
    case "channel_outbound_failures":
      return {
        what: d.last_error
          ? t("views:decision.healthAlert.what.channelOutboundError", {
              name: d.name,
              count: d.consecutive_failures,
              threshold: d.threshold,
              error: d.last_error,
            })
          : t("views:decision.healthAlert.what.channelOutbound", {
              name: d.name,
              count: d.consecutive_failures,
              threshold: d.threshold,
            }),
        impact: t("views:decision.healthAlert.impact.channelOutbound"),
        fix: t("views:decision.healthAlert.fix.channelOutbound"),
      }
    case "disk_low": {
      const node = d.local ? t("views:decision.healthAlert.localHost") : d.node_name
      return {
        what: t("views:decision.healthAlert.what.diskLow", {
          node,
          volume: d.mount_display,
          freeGb: fmtGiB(d.free_bytes),
          totalGb: fmtGiB(d.total_bytes),
          lowGb: fmtGiB(d.low_bytes),
          floorGb: fmtGiB(d.floor_bytes),
        }),
        impact: d.below_floor
          ? t("views:decision.healthAlert.impact.diskFloor", { floorGb: fmtGiB(d.floor_bytes) })
          : t("views:decision.healthAlert.impact.diskLow", { floorGb: fmtGiB(d.floor_bytes) }),
        fix: d.local
          ? t("views:decision.healthAlert.fix.diskLocal")
          : t("views:decision.healthAlert.fix.diskRemote"),
      }
    }
    case "node_outdated": {
      const node = d.local ? t("views:decision.healthAlert.localHost") : d.node_name
      return {
        what: d.upgrade_only
          ? t("views:decision.healthAlert.what.nodeUpgradeOnly", {
              node,
              nodeVersion: d.node_version,
              hubVersion: d.hub_version,
            })
          : t("views:decision.healthAlert.what.nodeOutdated", {
              node,
              nodeVersion: d.node_version,
              hubVersion: d.hub_version,
              minutes: d.behind_mins,
            }),
        impact: d.upgrade_only
          ? t("views:decision.healthAlert.impact.nodeUpgradeOnly")
          : t("views:decision.healthAlert.impact.nodeOutdated"),
        fix: t("views:decision.healthAlert.fix.nodeOutdated"),
      }
    }
    case "node_offline": {
      const node = d.local ? t("views:decision.healthAlert.localHost") : d.node_name
      return {
        what: t("views:decision.healthAlert.what.nodeOffline", {
          node,
          minutes: d.offline_mins,
          threshold: d.threshold_mins,
        }),
        impact: t("views:decision.healthAlert.impact.nodeOffline"),
        fix: t("views:decision.healthAlert.fix.nodeOffline"),
      }
    }
    case "orphan_resources": {
      const what = d.process_count > 0 && d.launch_agent_count > 0
        ? t("views:decision.healthAlert.what.orphanResources", {
            processes: d.process_count,
            agents: d.launch_agent_count,
          })
        : d.process_count > 0
          ? t("views:decision.healthAlert.what.orphanResourcesProcessesOnly", {
              processes: d.process_count,
            })
          : t("views:decision.healthAlert.what.orphanResourcesAgentsOnly", {
              agents: d.launch_agent_count,
            })
      return {
        what,
        impact: t("views:decision.healthAlert.impact.orphanResources"),
        fix: t("views:decision.healthAlert.fix.orphanResources"),
      }
    }
    case "plugin_credential": {
      const problem = t(`views:decision.healthAlert.credentialProblem.${d.problem}`)
      const fields = d.field_labels.join(", ")
      return {
        what: fields
          ? t("views:decision.healthAlert.what.pluginCredentialFields", {
              name: d.name,
              problem,
              fields,
            })
          : t("views:decision.healthAlert.what.pluginCredential", {
              name: d.name,
              problem,
            }),
        impact: t("views:decision.healthAlert.impact.pluginCredential"),
        fix:
          d.problem === "vault_unavailable"
            ? t("views:decision.healthAlert.fix.vaultUnavailable")
            : d.scope === "connection"
              ? t("views:decision.healthAlert.fix.credentialConnection")
              : t("views:decision.healthAlert.fix.credentialPlugin"),
      }
    }
  }
}

export function HealthAlertDecisionBody({
  w,
  act,
  busy,
  head,
  foot,
  promptOverride,
}: {
  w: Wait
  act: (choice: string, text?: string) => Promise<void>
  busy: boolean
  head: (title: ReactNode) => ReactNode
  foot: (c: ReactNode) => ReactNode
  promptOverride?: HealthAlertPrompt
}) {
  const t = useT()
  const view = decisionView(w.decision)
  const prompt: HealthAlertPrompt | undefined =
    promptOverride ??
    (view?.question.kind === "key" && view.question.template.code === "health_alert"
      ? view.question.template
      : undefined)

  if (!prompt) {
    return (
      <>
        {head(w.q)}
        {foot(
          <div className="flex flex-wrap gap-2">
            {w.options.includes("recheck") && (
              <Button size="sm" variant="outline" disabled={busy} onClick={() => void act("recheck")}>
                {t("views:decision.healthAlert.recheck")}
              </Button>
            )}
            <Button size="sm" variant="ghost" disabled={busy} onClick={() => void act("dismiss")}>
              {t("views:decision.healthAlert.dismiss")}
            </Button>
          </div>,
        )}
      </>
    )
  }

  const copy = healthAlertCopy(prompt, t)
  const nav = healthAlertHref(prompt)
  const isCritical = prompt.severity === "critical"

  return (
    <>
      {head(w.q)}
      <div className="flex flex-col gap-3 px-4 pb-3" data-health-alert-card={prompt.detail.kind}>
        <div className="flex flex-wrap items-center gap-2 type-footnote">
          <Badge variant={isCritical ? "destructive" : "secondary"} data-health-alert-severity={prompt.severity}>
            {t(`views:decision.healthAlert.severity.${prompt.severity}`)}
          </Badge>
          <Badge variant="outline">{t(`views:decision.healthAlert.class.${prompt.class}`)}</Badge>
        </div>

        <dl className="flex flex-col gap-2.5 rounded-lg bg-muted/60 p-3 type-footnote">
          <div className="flex flex-col gap-0.5" data-health-alert-what>
            <dt className="font-medium text-foreground/85">{t("views:decision.healthAlert.label.what")}</dt>
            <dd className="text-muted-foreground">{copy.what}</dd>
          </div>
          <div className="flex flex-col gap-0.5" data-health-alert-impact>
            <dt className="font-medium text-foreground/85">{t("views:decision.healthAlert.label.impact")}</dt>
            <dd className="text-muted-foreground">{copy.impact}</dd>
          </div>
          <div className="flex flex-col gap-0.5" data-health-alert-fix>
            <dt className="font-medium text-foreground/85">{t("views:decision.healthAlert.label.fix")}</dt>
            <dd className="text-muted-foreground">{copy.fix}</dd>
          </div>
        </dl>

        {prompt.detail.kind === "orphan_resources" && prompt.detail.items.length > 0 && (
          <ul className="flex flex-col gap-2 rounded-lg border px-3 py-2.5 type-footnote" data-health-alert-orphans>
            {prompt.detail.items.map((item) => {
              const age = fmtAge(item.age_secs, t)
              const failed = item.disposition === "reclaim_failed"
              return (
                <li key={`${item.kind}:${item.disposition}:${item.label}`} className="flex flex-col gap-1 border-border/60 [&+&]:border-t [&+&]:pt-2">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="flex flex-wrap items-center gap-1.5 min-w-0 font-mono text-xs text-foreground">
                      <Badge variant={failed ? "destructive" : "secondary"} size="sm">
                        {t(`views:decision.healthAlert.orphanDisposition.${item.disposition}`)}
                      </Badge>
                      <span>{t(`views:decision.healthAlert.orphanKind.${item.kind}`)} · {item.label}</span>
                      {item.pgid != null && <span className="text-muted-foreground">PGID {item.pgid}</span>}
                      {item.item_id && (
                        <a href={`#/items/${encodeURIComponent(item.item_id)}`} className="text-blue hover:underline">
                          {item.item_id}
                        </a>
                      )}
                    </span>
                    {age && <span className="shrink-0 tabular-nums text-muted-foreground">{age}</span>}
                  </div>
                  <div className="min-w-0 truncate font-mono text-xs text-muted-foreground">{item.detail}</div>
                  {item.error && <div className="text-xs text-destructive">{item.error}</div>}
                </li>
              )
            })}
          </ul>
        )}
      </div>

      {foot(
        <div className="flex flex-wrap items-center gap-2">
          {w.options.includes("reclaim_disk") && (
            <Button
              size="sm"
              disabled={busy}
              data-health-alert-reclaim
              onClick={() => void act("reclaim_disk")}
            >
              {t("views:decision.healthAlert.reclaimDisk")}
            </Button>
          )}
          <Button
            size="sm"
            variant="secondary"
            nativeButton={false}
            render={<a href={nav.href} />}
            data-health-alert-nav
          >
            {t(nav.labelKey as "views:decision.healthAlert.goConnections")}
          </Button>
          {w.options.includes("recheck") && (
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              data-health-alert-recheck
              onClick={() => void act("recheck")}
            >
              {t("views:decision.healthAlert.recheck")}
            </Button>
          )}
          {w.options.includes("dismiss") && (
            <Button
              size="sm"
              variant="ghost"
              disabled={busy}
              data-health-alert-dismiss
              onClick={() => void act("dismiss")}
            >
              {t("views:decision.healthAlert.dismiss")}
            </Button>
          )}
        </div>,
      )}
    </>
  )
}
