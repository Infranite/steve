import { useMemo, type ReactNode } from "react"
import { cn } from "cn"
import { CheckIcon, ChevronRightIcon, FileTextIcon } from "lucide-react"
import type { ItemGitResponse, ItemWorkflowResponse } from "@/gen"
import { useT } from "@/i18n"
import type { Item, Out } from "@/store"
import { SUMMARY_RAIL_MAX_OUTPUTS } from "./constants"
import { totalItemRelations } from "./relations-count"
import { aggregateSessionFiles } from "./session-files"
import type { WorkbenchPinnedTab } from "./state"

/**
 * The column beside the item while the workbench is closed: only what the page itself does not say. The plan step by
 * step, the size of the change, a workflow, dependencies and outputs when there are any, then the item's properties.
 * One quiet column: small labels and space, no boxes, no tabs (a label opens its workbench tab). No static imports of
 * the heavy affectUI diagram components.
 */
export function CollapsedSummaryRail({
  item,
  dependents,
  workflow,
  git,
  onExpandToTab,
  onOpenOutput,
  propertiesSlot,
}: {
  item: Item
  dependents: Item[]
  workflow: ItemWorkflowResponse | null
  git: ItemGitResponse | null
  onExpandToTab: (tab: WorkbenchPinnedTab) => void
  onOpenOutput: (out: Out) => void
  propertiesSlot: ReactNode
}) {
  const t = useT()
  const isBlocked = item.st === "block"
  const plan = item.plan ?? []
  const planDone = plan.filter((p) => p[1] === 1).length
  const wfRun = workflow?.run ?? null
  const files = useMemo(
    () => (git?.status === "ready" ? git.files : aggregateSessionFiles(item.ss)),
    [git, item.ss],
  )
  const fileCount = git?.status === "ready" ? git.total_files : files.length
  const add = git?.status === "ready" ? git.total_added : files.reduce((s, f) => s + f.added, 0)
  const del = git?.status === "ready" ? git.total_removed : files.reduce((s, f) => s + f.removed, 0)
  const branch = git?.branch ?? item.branch
  const depsCount = totalItemRelations(item, dependents)
  const blocksCount = item.detail
    ? new Set([...(item.deps ?? []), ...(item.relations ?? []).filter((r) => r.kind === "blocks").map((r) => r.item_id)]).size
    : (item.deps?.length ?? 0)
  const relatesCount = (item.relations ?? []).filter((r) => r.kind === "relates").length
  const fromCount = (item.relations ?? []).filter((r) => r.kind === "from").length
  const unhydratedOtherCount = item.detail ? 0 : Math.max(0, (item.relationsCount ?? 0) - blocksCount)

  const firstOpen = plan.findIndex((p) => !p[1])
  const running = item.st === "run"

  return (
    <aside
      className="flex h-full w-full flex-col divide-y divide-border/75 overflow-y-auto border-l border-border bg-sidebar px-5 py-5"
      data-item-side
      data-summary-rail
    >
      {/* the plan, step by step: where the work is in it is the one thing this column adds to the status line */}
      {plan.length > 0 && (
        <RailSection label={t("views:item.workbench.tabs.plan")} aside={`${planDone}/${plan.length}`} launch="plan" onLaunch={onExpandToTab} data-progress>
          <ol className="flex flex-col gap-1.5" data-rail-plan>
            {plan.map(([text, done], idx) => {
              const current = idx === firstOpen
              const mark = done === 1 ? "done" : done === 2 ? "skipped" : current ? "current" : "todo"
              return (
                <li key={idx} className="flex items-start gap-2.5 type-footnote" data-plan-step={mark}>
                  <span className="flex h-[18px] w-3 shrink-0 items-center justify-center" aria-hidden>
                    {done === 1 ? <CheckIcon className="size-3 text-tertiary" strokeWidth={2.25} />
                      : current ? <span className={cn("size-1.5 rounded-full bg-foreground", running && "dot-running")} />
                      : <span className="size-1.5 rounded-full border border-tertiary/70" />}
                  </span>
                  <span className={cn("line-clamp-2 min-w-0 break-words",
                    done === 1 ? "text-tertiary" : done === 2 ? "text-tertiary line-through" : current ? "font-medium text-foreground" : "text-muted-foreground")}>{text}</span>
                </li>
              )
            })}
          </ol>
        </RailSection>
      )}

      {/* what changed, as one line: the branch and its size; the Git workbench has the files and commits */}
      {(branch || item.hasBranch || fileCount > 0) && (
        <RailSection label={t("views:item.workbench.tabs.git")} launch="git" onLaunch={onExpandToTab}>
          <button
            type="button"
            onClick={() => onExpandToTab("git")}
            className="-mx-2 flex min-w-0 cursor-pointer flex-col gap-0.5 rounded-lg px-2 py-1.5 text-left hover:bg-accent"
            data-rail-changes
          >
            <span className="flex min-w-0 items-baseline gap-2">
              {/* the branch by name; while its name is not loaded, the size of the change stands in for it */}
              <span className={cn("min-w-0 flex-1 truncate type-footnote text-foreground/85", branch && "font-mono")}>{branch || t("views:item.workbench.git.files", { count: fileCount })}</span>
              {fileCount > 0 && (
                <span className="shrink-0 font-mono type-footnote tabular-nums">
                  <span className="text-success">+{add}</span> <span className={del ? "text-destructive" : "text-tertiary"}>−{del}</span>
                </span>
              )}
            </span>
            {branch && fileCount > 0 && <span className="type-footnote text-muted-foreground">{t("views:item.workbench.git.files", { count: fileCount })}</span>}
          </button>
        </RailSection>
      )}

      {wfRun && (
        <RailSection
          label={t("views:item.workbench.tabs.workflow")}
          aside={wfRun.calls.length > 0 ? `${wfRun.calls.filter((c) => c.status === "completed" && !(c.is_review && c.review_approved === false)).length}/${wfRun.calls.length}` : undefined}
          launch="workflow"
          onLaunch={onExpandToTab}
        >
          <p className="type-footnote text-muted-foreground">
            {t(`views:item.workbench.workflow.status.${wfRun.status}`)} ·{" "}
            {t("views:item.workbench.workflow.budget", { used: wfRun.cycle_attempts_used, limit: wfRun.cycle_attempts_limit, ver: wfRun.active_script_version })}
          </p>
        </RailSection>
      )}

      {depsCount > 0 && (
        <RailSection label={t("views:item.workbench.tabs.deps")} launch="deps" onLaunch={onExpandToTab} attention={isBlocked}>
          <p className={cn("type-footnote", isBlocked ? "text-attention" : "text-muted-foreground")}>
            {[
              `${t("views:item.workbench.deps.blockedBy")} ${blocksCount}`,
              `${t("views:item.workbench.deps.blocks")} ${dependents.length}`,
              relatesCount > 0 ? `${t("views:item.workbench.deps.relates")} ${relatesCount}` : "",
              fromCount > 0 ? `${t("views:item.workbench.deps.from")} ${fromCount}` : "",
              unhydratedOtherCount > 0 ? `${t("views:item.workbench.deps.otherRelations")} ${unhydratedOtherCount}` : "",
            ].filter(Boolean).join(" · ")}
          </p>
        </RailSection>
      )}

      {item.outs.length > 0 && (
        <RailSection label={t("views:item.workbench.tabs.outputs")} aside={String(item.outs.length)} launch="outputs" onLaunch={onExpandToTab}>
          <div className="flex flex-col">
            {item.outs.slice(0, SUMMARY_RAIL_MAX_OUTPUTS).map((o) => (
              <button
                key={o[3]}
                type="button"
                onClick={() => onOpenOutput(o)}
                className="-mx-2 flex cursor-pointer items-center gap-2 rounded-lg px-2 py-1.5 text-left type-footnote hover:bg-accent"
              >
                <FileTextIcon className="size-3.5 shrink-0 text-tertiary" />
                <span className="min-w-0 flex-1 truncate text-foreground">{o[1]}</span>
                <span className="shrink-0 text-tertiary">{o[0]}</span>
              </button>
            ))}
          </div>
        </RailSection>
      )}

      <RailSection label={t("views:itemState.details")} data-details>
        {propertiesSlot}
      </RailSection>
    </aside>
  )
}

/* one part of the rail: a small label (which opens its workbench tab when there is one) and its content, no box */
function RailSection({ label, aside, launch, onLaunch, attention, children, ...rest }: {
  label: string
  aside?: string
  launch?: WorkbenchPinnedTab
  onLaunch?: (tab: WorkbenchPinnedTab) => void
  attention?: boolean
  children: ReactNode
  "data-progress"?: boolean
  "data-details"?: boolean
}) {
  const head = <>
    <span>{label}</span>
    {aside && <span className="tabular-nums">{aside}</span>}
  </>
  const ink = attention ? "text-attention" : "text-tertiary"
  return (
    <section className="flex flex-col gap-2.5 py-4 first:pt-0 last:pb-0" {...rest}>
      {launch && onLaunch ? (
        <button type="button" onClick={() => onLaunch(launch)} data-workbench-launch={launch}
          className={cn("group/launch flex cursor-pointer items-center gap-1.5 self-stretch type-label hover:text-foreground", ink)}>
          {head}
          <ChevronRightIcon className="ml-auto size-3.5 opacity-0 transition-opacity group-hover/launch:opacity-100 [@media(hover:none)]:hidden" />
        </button>
      ) : (
        <div className={cn("flex items-center gap-1.5 type-label", ink)}>{head}</div>
      )}
      {children}
    </section>
  )
}
