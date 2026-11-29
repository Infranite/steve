import type { RAnnotation } from "@/api"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { groupOuts, isImageOut, type OutV } from "@/out-groups"
import { OutPreview } from "@/outputs"
import { tm, type Out } from "@/store"
import { Empty, Group, Row } from "@/ui"
import { cn } from "cn"
import { ChevronRightIcon, HistoryIcon } from "lucide-react"
import { useT } from "@/i18n"
import { outputDeliveryId } from "@/delivery"
import { lazyView } from "@/lazy"

const DeliveryView = lazyView(() => import("@/delivery-page").then((m) => ({ default: m.DeliveryView })))

/* the 产出 tab of an item: what the latest delivery handed over; the work record keeps the records of the work and what
 * earlier deliveries handed over, by delivery, each still openable. And the dialog an output opens in. */

const OUT_KINDS = ["branch", "commit", "pr", "file", "document", "report", "design", "plan"] as const
type OutKind = (typeof OUT_KINDS)[number]
export const outKindLabel = (kind: string, t: ReturnType<typeof useT>): string => {
  const k = kind.toLowerCase() as OutKind
  return (OUT_KINDS as readonly string[]).includes(k) ? t(`shell:outs.kind.${k}`) : kind
}

export type OutOpen = { o: Out; focus?: string }

function OutRowV({ x, anns, open, n }: { x: OutV<Out>; anns: RAnnotation[]; open: (o: Out) => void; n: string }) {
  const o = x.o, mine = anns.filter((a) => a.artifact_id === o[3]), drafts = mine.filter((a) => a.status !== "sent").length, t = useT()
  return (
    <Row title={<span className="break-words type-callout font-mono">{o[1]}</span>} sub={o[2] ?? undefined} onClick={() => open(o)} data-out={n} data-out-id={o[3]}>
      <span className="flex shrink-0 items-center gap-1.5 type-footnote text-muted-foreground">
        {drafts > 0 && <span className="rounded-full bg-attention/12 px-2 font-medium text-attention" data-out-drafts>{t("shell:outs.drafts", { count: drafts })}</span>}
        {mine.length - drafts > 0 && <span data-out-sent>{t("shell:outs.notes", { count: mine.length - drafts })}</span>}
        {x.record ? <span className="rounded-md bg-muted px-1.5">{t("shell:outs.record")}</span> : x.old ? <span className="rounded-md bg-muted px-1.5">{x.v < x.vs ? t("shell:outs.oldVersion") : t("shell:outs.earlier")}</span> : null}
        {x.vs > 1 && <span className="tabular-nums" data-out-ver>v{x.v}</span>}
        <span>{outKindLabel(o[0], t)}</span>
      </span>
      <ChevronRightIcon className="size-4 text-tertiary" />
    </Row>
  )
}

export function OutList({ outs, anns, open }: { outs: Out[]; anns: RAnnotation[]; open: (o: Out) => void }) {
  const t = useT()
  if (!outs.length) return <Empty title={t("shell:outs.empty")} sub={t("shell:outs.emptySub")} />
  const g = groupOuts(outs), count = g.records.reduce((n, r) => n + r.outs.length, 0)
  return (
    <div className="flex flex-col gap-4" data-outs>
      {g.final.length ? <div data-outs-final><Group>{g.final.map((x, n) => <OutRowV key={x.o[3]} x={x} anns={anns} open={open} n={String(n)} />)}</Group></div>
        : <div className="py-6 text-center type-callout text-muted-foreground" data-outs-none>{t("shell:outs.noFinal")}</div>}
      {count > 0 && <Collapsible defaultOpen={!g.final.length} data-out-records>
        <CollapsibleTrigger className="group/rec flex items-center gap-1.5 type-footnote text-muted-foreground hover:text-foreground" data-out-records-toggle>
          <ChevronRightIcon className="size-3.5 transition-transform duration-180 ease-(--ease-out) group-data-[panel-open]/rec:rotate-90" /><HistoryIcon className="size-3.5" />{t("shell:outs.records", { count })}<span className="text-tertiary">{t("shell:outs.recordsHint")}</span>
        </CollapsibleTrigger>
        <CollapsibleContent className="mt-2 flex flex-col gap-3 pl-5">
          {g.records.map((r) => <div key={r.delivery} data-out-delivery={r.delivery}>
            <div className="type-label text-tertiary">{t("shell:outs.delivery", { n: r.delivery })}{r.at ? ` · ${tm(r.at)}` : ""}</div>
            <Group>{r.outs.map((x) => <OutRowV key={x.o[3]} x={x} anns={anns} open={open} n={`r${r.delivery}-${x.o[3]}`} />)}</Group>
          </div>)}
        </CollapsibleContent>
      </Collapsible>}
    </div>
  )
}

/** Resolve version metadata and image siblings for one output inside its delivery group. */
export function resolveOutputMeta(outs: Out[], out: Out): { meta: OutV<Out> | undefined; siblings: Out[] } {
  const g = groupOuts(outs)
  const all = [...g.final, ...g.records.flatMap((r) => r.outs)]
  const meta = all.find((y) => y.o[3] === out[3])
  /* neighbours: the pictures of the same group (the outputs, or the same delivery in the record) */
  const group = !meta ? [] : g.final.includes(meta) ? g.final : g.records.find((r) => r.outs.includes(meta))?.outs ?? []
  const siblings = group.map((y) => y.o).filter(isImageOut)
  return { meta, siblings }
}

/** Shared subtitle metadata line (`kind · from ST-42 · v2 of 2 · record`) used by both OutDialog and workbench tabs. */
export function OutputMetaLine({ item, out, meta }: { item: string; out: Out; meta: OutV<Out> | undefined }) {
  const t = useT()
  return (
    <>
      {outKindLabel(out[0], t)} · {t("shell:outs.from", { item })}
      {meta && meta.vs > 1 && (
        <span className={cn(meta.v < meta.vs && "text-attention")} data-preview-ver>
          {" "}
          · {meta.v < meta.vs ? t("shell:outs.versionOfOld", { v: meta.v, count: meta.vs }) : t("shell:outs.versionOf", { v: meta.v, count: meta.vs })}
        </span>
      )}
      {meta?.record && ` · ${t("shell:outs.record")}`}
    </>
  )
}

/** Shared output preview body (Hub DeliveryView or Node-backed OutPreview) used by both OutDialog and workbench tabs. */
export function OutputPreviewBody({
  item,
  outs,
  anns,
  out,
  focus,
  siblings,
  onOpenOther,
  scrollableDelivery = false,
}: {
  item: string
  outs: Out[]
  anns: RAnnotation[]
  out: Out
  focus?: string
  siblings: Out[]
  onOpenOther: (o: Out, focus?: string) => void
  scrollableDelivery?: boolean
}) {
  const deliveryId = outputDeliveryId(out)
  if (deliveryId) {
    const view = <DeliveryView key={out[3]} id={deliveryId} embedded />
    return scrollableDelivery ? <div className="min-h-0 overflow-y-auto">{view}</div> : view
  }
  return (
    <OutPreview
      key={out[3]}
      o={out}
      item={item}
      anns={anns}
      focus={focus}
      siblings={siblings}
      outs={outs}
      onOpen={onOpenOther}
    />
  )
}

/** An output in a dialog; the pictures delivered with it are its neighbours. */
export function OutDialog({
  item,
  outs,
  anns,
  view,
  setView,
  onReview,
  reviewLabel,
}: {
  item: string
  outs: Out[]
  anns: RAnnotation[]
  view: OutOpen | null
  setView: (v: OutOpen | null) => void
  onReview?: () => void
  reviewLabel?: string
}) {
  const resolved = view ? resolveOutputMeta(outs, view.o) : null
  const t = useT()
  return (
    <Dialog open={!!view} onOpenChange={(o) => !o && setView(null)}>
      <DialogContent className="flex max-h-[92dvh] flex-col gap-4 rounded-2xl max-sm:max-w-[calc(100%-1rem)] max-sm:p-4 sm:max-w-240" data-preview>
        {/* the action sits at the header's end, beside the close button: an action, not a caption */}
        <DialogHeader className="gap-3 sm:flex-row sm:items-start sm:pr-10">
          <div className="flex min-w-0 flex-1 flex-col gap-1">
            <DialogTitle className="type-title break-words max-sm:pr-6">{view?.o[1]}</DialogTitle>
            <DialogDescription className="type-callout text-muted-foreground">
              {view && <OutputMetaLine item={item} out={view.o} meta={resolved?.meta} />}
            </DialogDescription>
          </div>
          {onReview && <Button size="sm" className="shrink-0 self-start" onClick={onReview} title={reviewLabel ?? t("views:item.messageBot")} data-output-review>{!reviewLabel || reviewLabel === t("views:item.messageBot") ? t("shell:outs.toBot") : reviewLabel}</Button>}
        </DialogHeader>
        {view && (
          <OutputPreviewBody
            item={item}
            outs={outs}
            anns={anns}
            out={view.o}
            focus={view.focus}
            siblings={resolved?.siblings ?? []}
            onOpenOther={(o, focus) => setView({ o, focus })}
            scrollableDelivery
          />
        )}
      </DialogContent>
    </Dialog>
  )
}
