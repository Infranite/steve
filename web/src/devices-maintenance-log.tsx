/* Unified automation & maintenance timeline for the Devices overview and Node settings. */
import { useState } from "react"
import { ChevronDownIcon } from "lucide-react"
import { useDevices } from "@/devices-data"
import { Badge } from "@/components/affect/badge-clean"
import { agoText } from "@/device-model"
import type { MaintenanceLogOutcome } from "@/gen"
import { useT } from "@/i18n"
import { date } from "@/i18n/format"
import { nodeHref, type NodeTab } from "@/node-detail-model"
import { st } from "@/store"
import { go } from "@/ui"
import { cn } from "cn"

const OUTCOME_TONE: Record<MaintenanceLogOutcome, "success" | "danger" | "warning" | "neutral"> = {
  succeeded: "success",
  failed: "danger",
  cancelled: "neutral",
  recorded: "neutral",
  unknown: "warning",
}

const DEFAULT_LIMIT = 8

/** Collapsible or flat maintenance & automatic-action audit timeline. */
export function MaintenanceLogSection({
  nodeId,
  limit = DEFAULT_LIMIT,
  compact = false,
  hrefFor = nodeHref,
}: {
  nodeId?: string
  limit?: number
  compact?: boolean
  hrefFor?: (id: string, tab: NodeTab) => string
}) {
  const t = useT()
  const { maintenanceLog, maintenanceLogError } = useDevices()
  const [expanded, setExpanded] = useState(false)

  const filtered = nodeId ? maintenanceLog.filter((e) => e.node_id === nodeId) : maintenanceLog
  const visible = expanded ? filtered.slice(0, 40) : filtered.slice(0, limit)

  if (compact && (!st.owner || (!maintenanceLog.length && !maintenanceLogError))) return null

  return (
    <section className="flex min-w-0 flex-col gap-2" data-maintenance-log={nodeId ?? "fleet"}>
      <header className="flex items-center justify-between gap-3">
        <h2 className="type-headline text-foreground">{t("devices:maintenanceLog.title")}</h2>
        {filtered.length > limit && (
          <button
            type="button"
            className="inline-flex items-center gap-1 type-footnote text-muted-foreground hover:text-foreground"
            onClick={() => setExpanded((x) => !x)}
            data-maintenance-log-more
          >
            <span>{expanded ? t("devices:attn.less") : t("devices:maintenanceLog.more", { count: filtered.length - limit })}</span>
            <ChevronDownIcon className={cn("size-3.5 transition-transform duration-150", expanded && "rotate-180")} aria-hidden />
          </button>
        )}
      </header>

      {maintenanceLogError && (
        <p className="type-footnote text-muted-foreground">{t("devices:loadFailed", { error: maintenanceLogError })}</p>
      )}

      {visible.length === 0 ? (
        <div className="devices-surface px-4 py-3 type-footnote text-muted-foreground" data-maintenance-log-empty>
          {t("devices:maintenanceLog.empty")}
        </div>
      ) : (
        <div className="devices-surface divide-y divide-border/70">
          {visible.map((entry) => {
            const tone = OUTCOME_TONE[entry.outcome] ?? "neutral"
            const dotClass =
              tone === "success"
                ? "bg-success"
                : tone === "danger"
                  ? "bg-destructive"
                  : tone === "warning"
                    ? "bg-attention"
                    : "bg-muted-foreground/50"
            const targetHref = hrefFor(entry.node_id, "settings")
            return (
              <div
                key={entry.id}
                className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2.5 type-callout"
                data-maintenance-entry={entry.action}
              >
                <span className={cn("size-2 shrink-0 rounded-full", dotClass)} aria-hidden />
                <span className="min-w-0 flex-1 basis-56 text-foreground">
                  {!nodeId && (
                    <a
                      href={targetHref}
                      className="devices-link mr-2 font-medium"
                      onClick={(e) => {
                        e.preventDefault()
                        go(targetHref)
                      }}
                    >
                      {entry.node_name || entry.node_id}
                    </a>
                  )}
                  <span className="text-foreground/90">{entry.summary}</span>
                  {entry.detail?.trim() && !entry.summary.includes(entry.detail.trim()) && (
                    <span className="ml-2 type-footnote text-muted-foreground">{entry.detail}</span>
                  )}
                </span>
                <span className="ml-auto flex shrink-0 items-center gap-2">
                  <Badge tone={tone} size="sm">
                    {t(`devices:maintenanceLog.outcome.${entry.outcome}`, { defaultValue: entry.outcome })}
                  </Badge>
                  <time
                    dateTime={new Date(entry.at).toISOString()}
                    title={date(entry.at, { dateStyle: "medium", timeStyle: "short" })}
                    className="type-footnote tabular-nums text-muted-foreground"
                  >
                    {agoText(entry.at)}
                  </time>
                </span>
              </div>
            )
          })}
        </div>
      )}
    </section>
  )
}
