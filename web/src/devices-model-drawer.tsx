/* Searchable model drawer (Dialog): full model list tucked away out of the primary tool row. */
import { useEffect, useMemo, useState } from "react"
import { SearchIcon } from "lucide-react"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { TextField } from "@/components/affect/text-field-clean"
import { Badge } from "@/components/affect/badge-clean"
import { ModelMark } from "@/components/harness-mark"
import type { DefaultModelSource } from "@/gen"
import { useT } from "@/i18n"

export function ModelDrawer({
  open,
  onClose,
  toolName,
  defaultModel,
  defaultModelSource,
  models,
}: {
  open: boolean
  onClose: () => void
  toolName: string
  defaultModel?: string
  defaultModelSource?: DefaultModelSource
  models: readonly string[]
}) {
  const t = useT()
  const [query, setQuery] = useState("")

  useEffect(() => {
    if (!open) setQuery("")
  }, [open])

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return models
    return models.filter((m) => m.toLowerCase().includes(q))
  }, [models, query])

  const sourceLabel = defaultModelSource
    ? t(`devices:harness.defaultModelSource.${defaultModelSource}`)
    : null

  return (
    <Dialog open={open} onOpenChange={(next) => { if (!next) onClose() }}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{t("devices:harness.drawerTitle", { name: toolName })}</DialogTitle>
          {defaultModel && (
            <DialogDescription>
              {t("devices:harness.drawerDefault", {
                model: defaultModel,
                source: sourceLabel ?? t("devices:harness.defaultModelSource.adapter_default"),
              })}
            </DialogDescription>
          )}
        </DialogHeader>
        <div className="flex flex-col gap-3" data-model-drawer>
        <TextField
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder={t("devices:harness.modelsSearchPlaceholder")}
          aria-label={t("devices:harness.modelsSearchPlaceholder")}
          prefix={<SearchIcon className="size-4" />}
          data-harness-models-search
        />
        <div className="flex items-center justify-between type-footnote tabular-nums text-muted-foreground">
          <span>{t("devices:harness.modelsSearchCount", { shown: filtered.length, total: models.length })}</span>
        </div>
        {filtered.length === 0 ? (
          <p className="py-6 text-center type-callout text-muted-foreground" data-harness-models-empty>
            {t("devices:harness.modelsSearchEmpty")}
          </p>
        ) : (
          <ul className="max-h-80 divide-y divide-border/60 overflow-y-auto rounded-lg border border-border/70">
            {filtered.map((m) => {
              const isDefault = defaultModel === m
              return (
                <li
                  key={m}
                  className="flex items-center gap-2.5 px-3 py-2 type-callout"
                  data-harness-model-item={m}
                >
                  <ModelMark model={m} className="size-4 shrink-0" />
                  <span className="min-w-0 flex-1 break-all font-mono text-[12.5px] text-foreground">{m}</span>
                  {isDefault && (
                    <Badge tone="neutral" size="sm">
                      {t("devices:harness.defaultModel")}
                    </Badge>
                  )}
                </li>
              )
            })}
          </ul>
        )}
        </div>
      </DialogContent>
    </Dialog>
  )
}
