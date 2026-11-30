/* Node maintenance & policy audit log ("维护与自动记录"): backed by Hub SQLite `node_audit` synced
 * from each Node's `<STEVE_HOME>/node/policy/audit.json` plus live `node` SSE updates. */
import { useCallback, useEffect, useState } from "react"
import { HistoryIcon } from "lucide-react"
import { api, type NodeMaintenanceLogEntry, type NodePolicyAuditAction, type NodePolicyAuditEntry } from "@/api"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import type { NodeView } from "@/device-model"
import { DCard, DRow } from "@/devices-ui"
import { useT } from "@/i18n"
import { ago, date } from "@/i18n/format"
import { st, useHubEvents, useStore } from "@/store"

const ACTION_TONE: Record<NodePolicyAuditAction, "warning" | "success" | "info" | "neutral"> = {
  relax: "warning",
  tighten: "success",
  passkey_enroll: "info",
  passkey_revoke: "neutral",
}

function policyTitle(t: ReturnType<typeof useT>, p: NodePolicyAuditEntry): string {
  if (p.key && p.from_value != null && p.to_value != null) {
    return `${p.key}: ${p.from_value} → ${p.to_value}`
  }
  if (p.passkey_label) {
    return p.passkey_label
  }
  return p.summary ?? t(`devices:maintenanceLog.actions.${p.action}`)
}

export function NodeMaintenanceLog({ v }: { v: NodeView }) {
  useStore()
  const t = useT()
  const [entries, setEntries] = useState<NodeMaintenanceLogEntry[]>([])
  const [loaded, setLoaded] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState("")
  const [rev, setRev] = useState(0)

  const reload = useCallback(() => setRev((x) => x + 1), [])
  useHubEvents(["node"], reload)

  const policySig = v.node?.host?.policy ? JSON.stringify(v.node.host.policy.recent_audit ?? v.node.host.policy.policy) : ""
  const visible = !v.local && st.owner

  useEffect(() => {
    if (!visible) return
    let active = true
    setBusy(true)
    api.nodeMaintenanceLog(v.id, 50)
      .then((res) => {
        if (!active) return
        setEntries(res.entries)
        setLoaded(true)
        setError("")
      })
      .catch((e) => {
        if (!active) return
        setError((e as Error).message)
      })
      .finally(() => {
        if (active) setBusy(false)
      })
    return () => { active = false }
  }, [v.id, visible, policySig, rev])

  if (!visible) return null

  return (
    <DCard
      icon={<HistoryIcon />}
      title={t("devices:maintenanceLog.title")}
      sub={t("devices:maintenanceLog.sub")}
      action={
        <Button size="xs" variant="ghost" disabled={busy} onClick={reload} data-maintenance-log-refresh>
          {busy && <Spinner className="size-3" />}
          {t("common:action.refresh")}
        </Button>
      }
      data-node-maintenance-log
    >
      {error && (
        <div className="mx-5 mb-3 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2 type-footnote text-destructive" data-maintenance-log-error>
          {t("devices:maintenanceLog.loadError", { error })}
        </div>
      )}
      {!error && !loaded && busy && (
        <div className="flex items-center gap-2 px-5 pb-4 type-callout text-muted-foreground">
          <Spinner className="size-3.5" />
          <span>{t("common:state.loading")}</span>
        </div>
      )}
      {loaded && entries.length === 0 && !error && (
        <p className="px-5 pb-5 type-callout text-muted-foreground" data-maintenance-log-empty>
          {t("devices:maintenanceLog.empty")}
        </p>
      )}
      {entries.length > 0 && (
        <div className="border-t border-border/70">
          {entries.map((entry) => {
            const p = entry.policy
            const actorLabel = entry.actor_name ?? p?.actor ?? entry.actor
            if (p) {
              return (
                <DRow
                  key={entry.id}
                  data-maintenance-entry={entry.id}
                  title={
                    <>
                      <Badge tone={ACTION_TONE[p.action]} size="sm" dot>
                        {t(`devices:maintenanceLog.actions.${p.action}`)}
                      </Badge>
                      <span className="font-mono type-callout text-foreground">{policyTitle(t, p)}</span>
                      <Badge tone="neutral" size="sm">
                        {t(`devices:maintenanceLog.paths.${p.path}`)}
                      </Badge>
                    </>
                  }
                  sub={
                    <>
                      {actorLabel && <span>{t("devices:maintenanceLog.actor", { actor: actorLabel })}</span>}
                      {p.passkey_label && (
                        <span>
                          {t("devices:maintenanceLog.passkey", {
                            label: p.passkey_label,
                            fp: p.passkey_fingerprint ?? "",
                          })}
                        </span>
                      )}
                      {p.summary && !p.key && <span className="font-mono">{p.summary}</span>}
                      <span title={date(entry.at, { dateStyle: "medium", timeStyle: "medium" })}>
                        {date(entry.at, { dateStyle: "short", timeStyle: "short" })} · {ago(entry.at)}
                      </span>
                    </>
                  }
                />
              )
            }
            const whatText = t(`devices:maintenanceLog.whats.${entry.what}`, { defaultValue: entry.what })
            return (
              <DRow
                key={entry.id}
                data-maintenance-entry={entry.id}
                title={
                  <>
                    <Badge tone="neutral" size="sm">{whatText}</Badge>
                    {entry.detail && <span className="font-mono type-callout text-foreground">{entry.detail}</span>}
                  </>
                }
                sub={
                  <>
                    {actorLabel && <span>{t("devices:maintenanceLog.actor", { actor: actorLabel })}</span>}
                    <span title={date(entry.at, { dateStyle: "medium", timeStyle: "medium" })}>
                      {date(entry.at, { dateStyle: "short", timeStyle: "short" })} · {ago(entry.at)}
                    </span>
                  </>
                }
              />
            )
          })}
        </div>
      )}
    </DCard>
  )
}
