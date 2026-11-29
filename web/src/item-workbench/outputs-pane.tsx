import type { RAnnotation } from "@/api"
import { Button } from "@/components/ui/button"
import { useT } from "@/i18n"
import { OutList, OutputMetaLine, OutputPreviewBody, resolveOutputMeta } from "@/item-outputs"
import type { Out } from "@/store"

/** Single output list for the Outputs workbench tab (grouped final outputs + collapsible delivery records). */
export function OutputsWorkbenchPane({
  outs,
  anns,
  onOpenOutput,
}: {
  outs: Out[]
  anns: RAnnotation[]
  onOpenOutput: (o: Out) => void
}) {
  return (
    <div className="flex flex-col gap-4" data-workbench-outputs>
      <OutList outs={outs} anns={anns} open={onOpenOutput} />
    </div>
  )
}

/** Shared output preview embedded inside a closable Workbench tab or Mobile Bottom Sheet. */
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
  const { meta, siblings } = resolveOutputMeta(outs, out)

  return (
    <div className="flex flex-col gap-3" data-preview>
      <div className="flex flex-wrap items-start gap-2 border-b border-border/60 pb-3">
        <div className="min-w-0 flex-1">
          <h2 className="break-words type-headline text-foreground">{out[1]}</h2>
          <p className="mt-0.5 type-footnote text-muted-foreground">
            <OutputMetaLine item={item} out={out} meta={meta} />
          </p>
        </div>
        {onReview && (
          <Button size="xs" variant="outline" onClick={onReview} data-output-review>
            {!reviewLabel || reviewLabel === t("views:item.messageBot") ? t("shell:outs.toBot") : reviewLabel}
          </Button>
        )}
      </div>

      <OutputPreviewBody
        item={item}
        outs={outs}
        anns={anns}
        out={out}
        focus={focus}
        siblings={siblings}
        onOpenOther={onOpenOther}
      />
    </div>
  )
}
