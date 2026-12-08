/* Structured owner decision card sections (impact, folded Markdown body, plain-language terms,
 * link-only sources) and option mapping adhering to ST-274 Quiet UI rules.
 * All branching uses bounded ASCII codes or numeric limits — never Chinese string comparisons. */
import { useState, type ReactNode } from "react"
import { ExternalLinkIcon, Link2Icon } from "lucide-react"
import { cn } from "cn"
import {
  needsCardBodyFold,
  optionEffectRows,
  previewFoldedBody,
  sourceBadgePrefix,
} from "@/card-format"
import type { DecisionOption } from "@/components/affect/decision-card"
import { Markdown } from "@/components/markdown"
import type { CardOption, CardSource, DecisionCard } from "@/gen"
import { useT } from "@/i18n"
import type { Wait } from "@/store"
import { go } from "@/ui"

export { displayChars, needsCardBodyFold, previewFoldedBody } from "@/card-format"

function SourceChip({ s }: { s: CardSource }) {
  const prefix = sourceBadgePrefix(s.kind)
  const href = s.href?.trim()
  const external = !!href && (href.startsWith("https://") || href.startsWith("http://"))
  const baseCls =
    "inline-flex min-w-0 max-w-full items-center gap-1 rounded-md border border-border/70 bg-muted/40 px-2 py-0.5 type-footnote text-muted-foreground transition-colors"
  if (!href) {
    return (
      <span className={baseCls} data-card-source={s.kind} title={`${prefix}: ${s.label}`}>
        <span className="truncate">{s.label}</span>
      </span>
    )
  }
  if (external) {
    return (
      <a
        href={href}
        target="_blank"
        rel="noopener noreferrer"
        className={cn(baseCls, "hover:bg-muted hover:text-foreground hover:underline")}
        data-card-source={s.kind}
      >
        <ExternalLinkIcon className="size-3 shrink-0 opacity-75" aria-hidden />
        <span className="truncate">{s.label}</span>
      </a>
    )
  }
  return (
    <a
      href={href}
      onClick={(e) => {
        e.preventDefault()
        go(href)
      }}
      className={cn(baseCls, "hover:bg-muted hover:text-foreground hover:underline")}
      data-card-source={s.kind}
    >
      <Link2Icon className="size-3 shrink-0 opacity-75" aria-hidden />
      <span className="truncate">{s.label}</span>
    </a>
  )
}

export function CardOptionEffects({
  options,
  optionIds,
  className,
}: {
  options?: CardOption[]
  optionIds?: string[]
  className?: string
}) {
  const t = useT()
  const rows = optionEffectRows(options, optionIds ?? true)
  if (!rows.length) return null
  const sep = t("core:card.pairSeparator")
  return (
    <div className={cn("flex flex-col gap-0.5 type-footnote text-muted-foreground", className)} data-card-option-effects>
      {rows.map((opt) => (
        <div key={opt.id}>
          <span className="font-medium text-foreground/85">{opt.label}</span>
          {sep}
          {opt.effect}
        </div>
      ))}
    </div>
  )
}

export function StructuredCardBody({
  card,
  hideBody = false,
  showOptionEffects = false,
  className,
  extra,
}: {
  card?: DecisionCard
  hideBody?: boolean
  showOptionEffects?: boolean | string[]
  className?: string
  extra?: ReactNode
}) {
  const t = useT()
  const [expanded, setExpanded] = useState(false)
  if (!card) return extra ? <div className={cn("flex min-w-0 flex-col gap-2", className)}>{extra}</div> : null

  const impact = card.impact.trim()
  const body = card.body.trim()
  const showBody = !hideBody && body.length > 0
  const foldable = showBody && needsCardBodyFold(body)
  const renderedBody = foldable && !expanded ? previewFoldedBody(body) : body
  const hasTerms = card.terms.length > 0
  const hasSources = card.sources.length > 0
  const effectFilter = Array.isArray(showOptionEffects) ? showOptionEffects : undefined
  const hasEffects = optionEffectRows(card.options, showOptionEffects).length > 0

  if (!impact && !showBody && !hasTerms && !hasSources && !hasEffects && !extra) {
    return null
  }

  return (
    <div className={cn("flex min-w-0 flex-col gap-2", className)} data-structured-card>
      {impact && (
        <div
          className="rounded-lg border border-border/55 bg-muted/35 px-2.5 py-1.5 type-callout text-foreground/90 leading-snug"
          data-card-impact
        >
          {impact}
        </div>
      )}
      {showBody && (
        <div className="min-w-0" data-card-body-wrap>
          <div
            className="min-w-0 break-words text-sm leading-relaxed text-foreground/85 [&_ul]:my-1 [&_ul]:list-disc [&_ul]:pl-5 [&_ol]:my-1 [&_ol]:list-decimal [&_ol]:pl-5 [&_li]:my-0.5 [&_p]:my-1 [&_strong]:font-semibold [&_strong]:text-foreground [&_[data-streamdown=strong]]:font-semibold [&_[data-streamdown=strong]]:text-foreground [&_code]:rounded [&_code]:bg-muted [&_code]:px-1 [&_code]:py-0.5 [&_code]:text-[0.85em] [&_pre]:my-1.5 [&_pre]:max-h-60 [&_pre]:overflow-auto [&_pre]:rounded-lg [&_pre]:bg-muted/70 [&_pre]:p-2.5 [&_:is(h1,h2,h3,h4,h5,h6)]:mt-1.5 [&_:is(h1,h2,h3,h4,h5,h6)]:mb-1 [&_:is(h1,h2,h3,h4,h5,h6)]:[font:inherit]! [&_:is(h1,h2,h3,h4,h5,h6)]:font-medium! [&_:is(h1,h2,h3,h4,h5,h6)]:text-foreground"
            data-card-body
            data-card-folded={foldable && !expanded ? "true" : "false"}
          >
            <Markdown text={renderedBody} />
          </div>
          {foldable && (
            <button
              type="button"
              onClick={() => setExpanded((v) => !v)}
              aria-expanded={expanded}
              className="mt-1 inline-flex items-center rounded-md px-1.5 py-0.5 type-footnote font-medium text-muted-foreground hover:bg-muted hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring"
              data-card-body-toggle
            >
              {expanded ? t("core:card.collapseBody") : t("core:card.expandBody")}
            </button>
          )}
        </div>
      )}
      {hasTerms && (
        <div
          className="flex flex-col gap-1 rounded-lg border border-border/50 bg-muted/30 px-2.5 py-1.5 type-footnote"
          data-card-terms
        >
          {card.terms.map((item) => (
            <div key={item.term} className="min-w-0 break-words leading-snug" data-card-term={item.term}>
              <span className="font-mono font-medium text-foreground">{item.term}</span>
              <span className="text-muted-foreground">
                {t("core:card.pairSeparator")}
                {item.plain}
              </span>
            </div>
          ))}
        </div>
      )}
      {hasSources && (
        <div className="flex flex-wrap items-center gap-1.5" data-card-sources>
          <span className="type-footnote text-muted-foreground">{t("core:card.sourcePrefix")}</span>
          {card.sources.map((src, idx) => (
            <SourceChip key={`${src.kind}:${src.label}:${idx}`} s={src} />
          ))}
        </div>
      )}
      {hasEffects && <CardOptionEffects options={card.options} optionIds={effectFilter} />}
      {extra}
    </div>
  )
}

export function cardOptionById(card: DecisionCard | undefined, id: string): CardOption | undefined {
  return card?.options.find((opt) => opt.id === id)
}

export function mapCardOptions(
  w: Wait,
  attrs?: (opt: CardOption) => Record<string, string | undefined> | undefined,
): DecisionOption[] {
  const opts = w.card?.options ?? []
  return opts.map((opt) => ({
    id: opt.id,
    title: opt.label,
    summary: opt.effect || undefined,
    recommended: opt.recommended || undefined,
    attrs: attrs?.(opt),
  }))
}
