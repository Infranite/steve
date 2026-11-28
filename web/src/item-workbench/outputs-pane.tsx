import { useMemo } from "react"
import { FileImageIcon, FileTextIcon, FolderIcon, FolderOpenIcon, PackageIcon } from "lucide-react"
import type { RAnnotation } from "@/api"
import { TreeView, type TreeNode } from "@/components/affect/tree-view-clean"
import { Button } from "@/components/ui/button"
import { outputDeliveryId } from "@/delivery"
import { useT } from "@/i18n"
import { OutList } from "@/item-outputs"
import { lazyView } from "@/lazy"
import { groupOuts, isImageOut } from "@/out-groups"
import { OutPreview } from "@/outputs"
import type { Out } from "@/store"
import { cn } from "cn"

const DeliveryView = lazyView(() => import("@/delivery-page").then((m) => ({ default: m.DeliveryView })))

export function OutputsWorkbenchPane({
  outs,
  anns,
  onOpenOutput,
}: {
  outs: Out[]
  anns: RAnnotation[]
  onOpenOutput: (o: Out) => void
}) {
  const t = useT()
  const grouped = useMemo(() => groupOuts(outs), [outs])

  const treeItems: TreeNode[] = useMemo(() => {
    const out: TreeNode[] = []
    if (grouped.final.length) {
      out.push({
        id: "dir-final",
        label: t("views:item.workbench.tabs.outputs"),
        icon: <FolderIcon className="size-4 text-blue" />,
        openIcon: <FolderOpenIcon className="size-4 text-blue" />,
        meta: String(grouped.final.length),
        children: grouped.final.map((x) => ({
          id: x.o[3],
          label: x.o[1],
          icon: isImageOut(x.o) ? <FileImageIcon className="size-4 text-success" /> : <FileTextIcon className="size-4 text-muted-foreground" />,
          meta: x.vs > 1 ? `v${x.v}` : x.o[0],
        })),
      })
    }
    if (grouped.records.length) {
      const recOuts = grouped.records.flatMap((r) => r.outs)
      out.push({
        id: "dir-records",
        label: t("shell:outs.records", { count: recOuts.length }),
        icon: <FolderIcon className="size-4 text-muted-foreground" />,
        openIcon: <FolderOpenIcon className="size-4 text-muted-foreground" />,
        meta: String(recOuts.length),
        children: recOuts.map((x) => ({
          id: x.o[3],
          label: x.o[1],
          icon: <PackageIcon className="size-4 text-muted-foreground" />,
          meta: x.vs > 1 ? `v${x.v}` : x.o[0],
        })),
      })
    }
    return out
  }, [grouped, t])

  return (
    <div className="flex flex-col gap-5" data-workbench-outputs>
      <OutList outs={outs} anns={anns} open={onOpenOutput} />

      {treeItems.length > 0 && (
        <div className="border-t border-border/50 pt-3">
          <div className="mb-2 type-label text-tertiary">{t("views:item.workbench.outputs.treeTitle")}</div>
          <TreeView
            aria-label={t("views:item.workbench.outputs.treeTitle")}
            items={treeItems}
            defaultExpanded={["dir-final"]}
            onSelect={(id) => {
              const found = outs.find((o) => o[3] === id)
              if (found) onOpenOutput(found)
            }}
          />
        </div>
      )}
    </div>
  )
}

/** Real `<OutPreview>` + `<AnnBar>` embedded inside a closable Workbench tab or Mobile Bottom Sheet. */
export function EmbeddedOutputPreview({
  item,
  outs,
  anns,
  out,
  focus,
  onOpenOther,
  onReview,
  reviewLabel,
}: {
  item: string
  outs: Out[]
  anns: RAnnotation[]
  out: Out
  focus?: string
  onOpenOther: (o: Out, focus?: string) => void
  onReview?: () => void
  reviewLabel?: string
}) {
  const t = useT()
  const g = groupOuts(outs)
  const all = [...g.final, ...g.records.flatMap((r) => r.outs)]
  const x = all.find((y) => y.o[3] === out[3])
  const group = !x ? [] : g.final.includes(x) ? g.final : g.records.find((r) => r.outs.includes(x))?.outs ?? []
  const siblings = group.map((y) => y.o).filter(isImageOut)

  return (
    <div className="flex flex-col gap-3" data-preview>
      <div className="flex flex-wrap items-start gap-2 border-b border-border/60 pb-3">
        <div className="min-w-0 flex-1">
          <h2 className="break-words type-headline text-foreground">{out[1]}</h2>
          <p className="mt-0.5 type-footnote text-muted-foreground">
            {out[0]} · {t("shell:outs.from", { item })}
            {x && x.vs > 1 && (
              <span className={cn(x.v < x.vs && "text-attention")} data-preview-ver>
                {" "}
                · {x.v < x.vs ? t("shell:outs.versionOfOld", { v: x.v, count: x.vs }) : t("shell:outs.versionOf", { v: x.v, count: x.vs })}
              </span>
            )}
            {x?.record && ` · ${t("shell:outs.record")}`}
          </p>
        </div>
        {onReview && (
          <Button size="xs" variant="outline" onClick={onReview} data-output-review>
            {!reviewLabel || reviewLabel === t("views:item.messageBot") ? t("shell:outs.toBot") : reviewLabel}
          </Button>
        )}
      </div>

      {outputDeliveryId(out) ? (
        <DeliveryView key={out[3]} id={outputDeliveryId(out)!} embedded />
      ) : (
        <OutPreview
          key={out[3]}
          o={out}
          item={item}
          anns={anns}
          focus={focus}
          siblings={siblings}
          outs={outs}
          onOpen={(next, f) => onOpenOther(next, f)}
        />
      )}
    </div>
  )
}
