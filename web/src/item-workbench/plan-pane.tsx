import { useMemo } from "react"
import { cn } from "cn"
import { AgentPlan, type PlanStep as AffectPlanStep } from "@/components/affect/agent-plan-clean"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { useT } from "@/i18n"
import type { Item } from "@/store"
import { planLabels } from "./diagram-labels"

/**
 * Single shared Plan renderer (affectUI `AgentPlan` + folded previous rounds),
 * used by both the desktop Plan workbench tab and the mobile properties Sheet.
 */
export function ItemPlanView({ item }: { item: Item }) {
  const t = useT()
  const plan = item.plan ?? []
  const planSteps: AffectPlanStep[] = useMemo(() => {
    const firstOpen = plan.findIndex((p) => !p[1])
    return plan.map(([title, done], idx) => ({
      id: `p-${idx}`,
      title,
      status: done === 1 ? "done" : done === 2 ? "skipped" : idx === firstOpen && item.st === "run" ? "active" : "pending",
    }))
  }, [item.st, plan])

  const doneCount = plan.filter((p) => p[1] === 1).length

  if (!planSteps.length && !item.rounds.length) {
    return <p className="type-callout text-muted-foreground">{t("views:item.workbench.plan.empty")}</p>
  }

  return (
    <div data-plan data-progress>
      {item.rounds.length > 0 && planSteps.length > 0 && (
        <div className="mb-2 type-footnote tabular-nums text-muted-foreground">
          {t("views:item.roundCurrent", { n: item.rounds.length + 1, done: doneCount, total: planSteps.length })}
        </div>
      )}
      {planSteps.length > 0 && (
        <AgentPlan
          title={t("views:item.workbench.plan.title")}
          steps={planSteps}
          status={item.st === "done" ? "done" : "running"}
          labels={planLabels(t)}
        />
      )}
      {item.rounds.length > 0 && (
        <div className="mt-3 flex flex-col gap-1.5">
          {item.rounds.map((r) => {
            const done = r.steps.filter((x) => x[1] === 1).length
            return (
              <Collapsible key={r.n} data-plan-round={r.end}>
                <CollapsibleTrigger className="type-footnote text-muted-foreground hover:text-foreground">
                  {t("views:item.round", { n: r.n })} ·{" "}
                  {r.end === "done"
                    ? t("views:item.roundDone", { done, total: r.steps.length })
                    : t("views:item.roundReplaced", { done, total: r.steps.length })}
                </CollapsibleTrigger>
                <CollapsibleContent>
                  <ol className="mt-1 flex flex-col gap-1 pl-4 type-footnote text-tertiary">
                    {r.steps.map(([label, d], idx) => (
                      <li key={idx} className={cn(r.end === "replaced" && !d && "line-through")}>
                        {label}
                      </li>
                    ))}
                  </ol>
                </CollapsibleContent>
              </Collapsible>
            )
          })}
        </div>
      )}
    </div>
  )
}
