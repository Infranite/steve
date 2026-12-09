import type { ReactNode } from "react"
import { HardDriveIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { decisionView } from "@/data/sync"
import { useT } from "@/i18n"
import { fmtBytes } from "@/stats/format"
import { st, type Wait } from "@/store"

/** Body for `disk_low` decisions: shows the low-space volume, per-item reclaimable build artifacts, and one-click cleanup. */
export function DiskLowDecisionBody({
  w,
  act,
  busy,
  head,
  foot,
}: {
  w: Wait
  act: (choice: string, text?: string) => Promise<void>
  busy: boolean
  head: (title: ReactNode) => ReactNode
  foot: (c: ReactNode) => ReactNode
}) {
  const t = useT()
  const view = decisionView(w.decision)
  const prompt = view?.question.kind === "key" && view.question.template.code === "disk_low"
    ? view.question.template
    : undefined

  return <>
    {head(w.q)}
    <div className="flex flex-col gap-3 px-4 pb-3" data-disk-low-card>
      {prompt && (
        <div className="flex flex-wrap items-center gap-2 rounded-lg bg-muted/60 px-3 py-2 type-footnote" data-disk-low-summary>
          <HardDriveIcon className="size-4 shrink-0 text-attention" />
          <span className="font-medium text-foreground">{prompt.volume || prompt.mount_point}</span>
          {prompt.mount_point && prompt.mount_point !== prompt.volume && (
            <span className="type-code text-muted-foreground">{prompt.mount_point}</span>
          )}
          <span className="text-muted-foreground tabular-nums">
            {t("views:decision.diskLowVolumeStats", {
              free: fmtBytes(prompt.free_bytes),
              total: fmtBytes(prompt.total_bytes),
              threshold: fmtBytes(prompt.threshold_bytes),
            })}
          </span>
          <Badge tone="warning" size="sm" className="ml-auto tabular-nums">
            {t("views:decision.diskLowReclaimableTotal", { bytes: fmtBytes(prompt.reclaimable_total_bytes) })}
          </Badge>
        </div>
      )}
      {prompt && prompt.items.length > 0 ? (
        <div className="flex flex-col gap-1.5">
          <div className="type-footnote font-medium text-foreground/80">
            {t("views:decision.diskLowItemsTitle", { count: prompt.items.length })}
          </div>
          <ul className="flex max-h-64 flex-col gap-1.5 overflow-y-auto" data-disk-low-items>
            {prompt.items.map((it) => (
              <li
                key={it.item_id}
                className="flex items-start justify-between gap-3 rounded-md border border-border/70 px-2.5 py-1.5 type-footnote"
                data-disk-low-item={it.item_id}
              >
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <a href={`#/items/${it.item_id}`} className="font-medium hover:underline">
                      <span className="font-mono tabular-nums">{it.item_id}</span> {it.title}
                    </a>
                    <span className="text-tertiary">
                      <span className="hidden sm:inline">· </span>
                      {t(`views:decision.diskLowPhase.${it.phase}` as "views:decision.diskLowPhase.closed", { defaultValue: it.phase })}
                      {" · "}
                      {t(`views:decision.diskLowLocation.${it.location}` as "views:decision.diskLowLocation.scratch", { defaultValue: it.location })}
                    </span>
                  </div>
                  {it.paths && it.paths.length > 0 && (
                    <div className="mt-0.5 truncate type-code text-muted-foreground" title={it.paths.join(", ")}>
                      {it.paths.join(" · ")}
                    </div>
                  )}
                </div>
                <span className="shrink-0 font-medium tabular-nums text-foreground">
                  {fmtBytes(it.reclaimable_bytes)}
                </span>
              </li>
            ))}
          </ul>
        </div>
      ) : (
        <p className="type-footnote text-muted-foreground">{t("views:decision.diskLowEmpty")}</p>
      )}
      <p className="type-footnote text-muted-foreground">{t("views:decision.diskLowSafeNote")}</p>
    </div>
    {foot(
      <div className="flex w-full flex-wrap items-center justify-between gap-2">
        {st.owner && (
          <a href="#/settings/storage" className="type-footnote text-muted-foreground hover:text-foreground hover:underline">
            {t("views:decision.diskLowOpenSettings")}
          </a>
        )}
        <div className="ml-auto flex flex-wrap gap-2">
          <Button size="sm" variant="outline" disabled={busy} data-disk-low-later onClick={() => void act("later")}>
            {t("views:decision.diskLowLater")}
          </Button>
          {w.options.includes("reclaim_all") && (
            <Button size="sm" disabled={busy} data-disk-low-reclaim onClick={() => void act("reclaim_all")}>
              {t("views:decision.diskLowReclaimAll")}
            </Button>
          )}
        </div>
      </div>,
    )}
  </>
}
