import { useMemo, type ReactNode } from "react"
import { cn } from "cn"
import { FileTextIcon, GitBranchIcon } from "lucide-react"
import { Progress } from "@/components/ui/progress"
import type { ItemGitResponse, ItemWorkflowResponse } from "@/gen"
import { useT } from "@/i18n"
import type { Item, Out } from "@/store"
import { SUMMARY_RAIL_MAX_OUTPUTS } from "./constants"
import { aggregateSessionFiles } from "./session-files"
import type { WorkbenchPinnedTab } from "./state"

/**
 * Quiet, borderless 304px Desktop Summary Rail shown when the full Multi-Tab Workbench is collapsed.
 * Follows SessionPanel's exact "one quiet column without boxes" aesthetic (space + small labels + thin hairlines)
 * and keeps zero static imports of heavy affectUI diagram components.
 */
export function CollapsedSummaryRail({
  item,
  dependents,
  workflow,
  git,
  onExpandToTab,
  onOpenOutput,
  onOpenDiff,
  propertiesSlot,
}: {
  item: Item
  dependents: Item[]
  workflow: ItemWorkflowResponse | null
  git: ItemGitResponse | null
  onExpandToTab: (tab: WorkbenchPinnedTab) => void
  onOpenOutput: (out: Out) => void
  onOpenDiff: (path: string) => void
  propertiesSlot: ReactNode
}) {
  const t = useT()
  const isBlocked = item.st === "block"
  const plan = item.plan ?? []
  const planDone = plan.filter((p) => p[1] === 1).length
  const planCurrent = plan.find((p) => !p[1])?.[0]
  const wfRun = workflow?.run ?? null
  const files = useMemo(
    () => (git?.status === "ready" ? git.files : aggregateSessionFiles(item.ss)),
    [git, item.ss],
  )
  const add = files.reduce((s, f) => s + f.added, 0)
  const del = files.reduce((s, f) => s + f.removed, 0)
  const branch = git?.branch ?? item.branch
  const depsCount = (item.deps?.length ?? 0) + dependents.length

  return (
    <aside
      className="flex h-full w-full flex-col overflow-y-auto border-l border-sidebar-border bg-sidebar/60 px-4 py-4"
      data-item-side
      data-summary-rail
    >
      <div className="mb-2 flex items-center justify-between">
        <span className="type-label text-tertiary">{t("views:item.workbench.summary")}</span>
        <span className="type-footnote text-tertiary">{t("views:item.workbench.summaryHint")}</span>
      </div>

      {/* Compact 1-click workbench tabs (active summary tab + expandable workbench panes) */}
      <div className="mb-3 flex flex-wrap gap-1 border-b border-border/50 pb-3" role="tablist" data-summary-launchers>
        <button
          type="button"
          role="tab"
          aria-selected={true}
          aria-label={t("views:item.workbench.tabs.summary")}
          data-seg="summary"
          className="inline-flex h-6 items-center gap-1 rounded-md bg-card px-2 type-footnote font-medium text-foreground shadow-xs ring-1 ring-border/70"
        >
          <span>{t("views:item.workbench.tabs.summary")}</span>
        </button>
        {([
          ["plan", t("views:item.workbench.tabs.plan")],
          ["workflow", t("views:item.workbench.tabs.workflow")],
          ["git", t("views:item.workbench.tabs.git")],
          ["outputs", t("views:item.workbench.tabs.outputs")],
          ["deps", t("views:item.workbench.tabs.deps")],
        ] as const).map(([tabId, label]) => (
          <button
            key={tabId}
            type="button"
            role="tab"
            aria-selected={false}
            aria-label={label}
            data-workbench-launch={tabId}
            data-seg={tabId}
            onClick={() => onExpandToTab(tabId)}
            className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md bg-muted/65 px-2 type-footnote text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <span>{label}</span>
            {tabId === "outputs" && item.outs.length > 0 && (
              <span className="font-mono text-[10px] text-tertiary" aria-hidden>{item.outs.length}</span>
            )}
          </button>
        ))}
      </div>

      <div className="flex flex-col divide-y divide-border/50">
        {/* 1. Branch & Diff summary */}
        {(branch || files.length > 0) && (
          <section className="py-3 first:pt-0">
            <div className="flex items-center justify-between gap-2">
              <button
                type="button"
                onClick={() => onExpandToTab("git")}
                className="inline-flex min-w-0 cursor-pointer items-center gap-1.5 font-mono type-footnote font-medium text-blue hover:underline"
              >
                <GitBranchIcon className="size-3.5 shrink-0" />
                <span className="truncate">{branch || t("views:item.workbench.tabs.git")}</span>
              </button>
              {files.length > 0 && (
                <span className="shrink-0 font-mono type-footnote tabular-nums">
                  <span className="text-success">+{add}</span>{" "}
                  <span className={del ? "text-destructive" : "text-tertiary"}>−{del}</span>
                </span>
              )}
            </div>
            <div className="mt-2 flex items-center gap-2 type-footnote">
              <button
                type="button"
                onClick={() => (files[0]?.patch ? onOpenDiff(files[0].path) : onExpandToTab("git"))}
                className="cursor-pointer rounded-md bg-muted/70 px-2 py-1 text-foreground hover:bg-accent"
              >
                {t("views:item.workbench.git.subDiff", { count: files.length })}
              </button>
              <button
                type="button"
                onClick={() => onExpandToTab("git")}
                className="cursor-pointer rounded-md px-2 py-1 text-muted-foreground hover:bg-accent hover:text-foreground"
              >
                {t("views:item.workbench.git.subCommits")}
              </button>
            </div>
          </section>
        )}

        {/* 2. Current Plan progress */}
        {plan.length > 0 && (
          <section className="py-3" data-progress>
            <div className="flex items-center justify-between">
              <span className="type-label text-tertiary">{t("views:itemState.progress")}</span>
              <button
                type="button"
                onClick={() => onExpandToTab("plan")}
                className="cursor-pointer type-footnote tabular-nums text-blue hover:underline"
              >
                {planDone} / {plan.length} ↗
              </button>
            </div>
            <Progress
              value={(planDone / Math.max(1, plan.length)) * 100}
              className="mt-2 [&_[data-slot=progress-track]]:h-1.5 [&_[data-slot=progress-indicator]]:bg-blue"
            />
            {planCurrent && <p className="mt-1.5 truncate type-footnote text-foreground/85">{planCurrent}</p>}
          </section>
        )}

        {/* 3. Dynamic Workflow / Dependencies quick link */}
        {(wfRun || depsCount > 0) && (
          <section className="py-3">
            <div className="flex items-center justify-between">
              <span className={cn("type-label", isBlocked ? "text-attention" : "text-tertiary")}>
                {wfRun ? t("views:item.workbench.tabs.workflow") : t("views:item.workbench.tabs.deps")}
              </span>
              <button
                type="button"
                onClick={() => onExpandToTab(wfRun ? "workflow" : "deps")}
                className="cursor-pointer type-footnote text-blue hover:underline"
              >
                {t("views:item.workbench.expand")} ↗
              </button>
            </div>
            {wfRun ? (
              <p className="mt-1 type-footnote text-muted-foreground">
                {t(`views:item.workbench.workflow.status.${wfRun.status}`)} ·{" "}
                {t("views:item.workbench.workflow.budget", {
                  used: wfRun.cycle_attempts_used,
                  limit: wfRun.cycle_attempts_limit,
                  ver: wfRun.active_script_version,
                })}
              </p>
            ) : (
              <p className={cn("mt-1 type-footnote", isBlocked ? "text-attention" : "text-muted-foreground")}>
                {t("views:item.workbench.deps.blockedBy")} {item.deps?.length ?? 0} ·{" "}
                {t("views:item.workbench.deps.blocks")} {dependents.length}
              </p>
            )}
          </section>
        )}

        {/* 4. Latest Outputs (1-click opens closable preview tab) */}
        {item.outs.length > 0 && (
          <section className="py-3">
            <div className="mb-1.5 flex items-center justify-between">
              <span className="type-label text-tertiary">
                {t("views:item.workbench.tabs.outputs")} · {item.outs.length}
              </span>
              <button
                type="button"
                onClick={() => onExpandToTab("outputs")}
                className="cursor-pointer type-footnote text-muted-foreground hover:text-foreground"
              >
                {t("views:items.filterAll")}
              </button>
            </div>
            <div className="flex flex-col">
              {item.outs.slice(0, SUMMARY_RAIL_MAX_OUTPUTS).map((o) => (
                <button
                  key={o[3]}
                  type="button"
                  onClick={() => onOpenOutput(o)}
                  className="-mx-2 flex cursor-pointer items-center gap-2 rounded-lg px-2 py-1.5 text-left type-footnote hover:bg-accent"
                >
                  <FileTextIcon className="size-3.5 shrink-0 text-blue" />
                  <span className="min-w-0 flex-1 truncate text-foreground">{o[1]}</span>
                  <span className="shrink-0 text-tertiary">{o[0]}</span>
                </button>
              ))}
            </div>
          </section>
        )}

        {/* 5. Quiet borderless Properties (Linear / SessionPanel rhythm) */}
        <section className="py-3" data-details>
          <div className="mb-2.5 type-label text-tertiary">{t("views:itemState.details")}</div>
          {propertiesSlot}
        </section>
      </div>
    </aside>
  )
}
