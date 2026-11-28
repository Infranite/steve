import { useEffect, useMemo, type ReactNode } from "react"
import { cn } from "cn"
import {
  ArrowUpRightIcon,
  FileDiffIcon,
  FileTextIcon,
  GitBranchIcon,
  InfoIcon,
  ListChecksIcon,
  NetworkIcon,
  PackageIcon,
  PanelRightCloseIcon,
  WorkflowIcon,
  XIcon,
} from "lucide-react"
import type { RAnnotation } from "@/api"
import { AgentPlan, type PlanStep as AffectPlanStep } from "@/components/affect/agent-plan-clean"
import { HarnessMark } from "@/components/harness-mark"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Progress } from "@/components/ui/progress"
import type { ItemGitResponse, ItemWorkflowResponse } from "@/gen"
import { useT } from "@/i18n"
import { Robot } from "@/robot"
import { botName, getSession, hm, type Item, type Out } from "@/store"
import { Status } from "@/ui"
import { DepsWorkbenchPane } from "./deps-pane"
import { aggregateSessionFiles, DiffTabPreview, GitWorkbenchPane } from "./git-pane"
import { EmbeddedOutputPreview, OutputsWorkbenchPane } from "./outputs-pane"
import type { ComposerRefAttachment, OpenWorkbenchTab, WorkbenchPinnedTab } from "./state"
import { WorkflowWorkbenchPane } from "./workflow-pane"

/**
 * Quiet, borderless 304px Desktop Summary Rail shown when the full Multi-Tab Workbench is collapsed.
 * Follows SessionPanel's exact "one quiet column without boxes" aesthetic (space + small labels + thin hairlines).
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
    () => (git?.status === "ready" && git.files.length ? git.files : aggregateSessionFiles(item.ss)),
    [git, item.ss],
  )
  const add = files.reduce((s, f) => s + f.added, 0)
  const del = files.reduce((s, f) => s + f.removed, 0)
  const branch = git?.branch ?? item.branch
  const depsCount = (item.deps?.length ?? 0) + dependents.length

  return (
    <aside
      className="hidden h-full w-[304px] shrink-0 flex-col overflow-y-auto border-l border-sidebar-border bg-sidebar/60 px-4 py-4 lg:flex"
      data-item-side
      data-summary-rail
    >
      <div className="mb-2 flex items-center justify-between">
        <span className="type-label text-tertiary">{t("views:item.workbench.summary")}</span>
        <span className="type-footnote text-tertiary">{t("views:item.workbench.summaryHint")}</span>
      </div>

      {/* Compact 1-click workbench launchers (quiet hairlines, zero boxed cards) */}
      <div className="mb-3 flex flex-wrap gap-1 border-b border-border/50 pb-3" role="tablist" data-summary-launchers>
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
              {item.outs.slice(0, 3).map((o) => (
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

/**
 * T3 Code / Doubao Work style Right-Hand Multi-Tab Workbench.
 * Operational tab order:
 * - Item view:    计划 → 工作流 → 改动·Git → 产出 → 依赖 | [Closable Output/Diff Tabs ×]
 * - Session view: 会话信息 → 改动·Git → 产出 → 工作流 → 依赖 | [Closable Output/Diff Tabs ×]
 */
export function RightWorkbench({
  view,
  item,
  dependents,
  activeSessionId,
  activeTab,
  onSelectTab,
  openTabs,
  onOpenOutputTab,
  onOpenDiffTab,
  onCloseTab,
  onSelectSession,
  onAttachRef,
  onReviewOutput,
  reviewLabel,
  workflow,
  workflowLoading,
  git,
  propertiesSlot,
  sessionPanelSlot,
  onCollapse,
}: {
  view: "item" | "session"
  item: Item | null
  dependents: Item[]
  activeSessionId?: string | null
  activeTab: string
  onSelectTab: (tabId: string) => void
  openTabs: OpenWorkbenchTab[]
  onOpenOutputTab: (out: Out, focus?: string, replaceTabId?: string) => void
  onOpenDiffTab: (path: string) => void
  onCloseTab: (tabId: string) => void
  onSelectSession?: (sid: string) => void
  onAttachRef?: (ref: ComposerRefAttachment) => void
  onReviewOutput?: () => void
  reviewLabel?: string
  workflow: ItemWorkflowResponse | null
  workflowLoading?: boolean
  git: ItemGitResponse | null
  propertiesSlot?: ReactNode
  sessionPanelSlot?: ReactNode
  onCollapse?: () => void
}) {
  const t = useT()
  const isBlocked = item?.st === "block"
  const wfRun = workflow?.run ?? null
  const plan = item?.plan ?? []
  const planDone = plan.filter((p) => p[1] === 1).length
  const files = useMemo(
    () => (git?.status === "ready" && git.files.length ? git.files : aggregateSessionFiles(item?.ss ?? (activeSessionId ? [activeSessionId] : []))),
    [activeSessionId, git, item?.ss],
  )
  const totalAdd = files.reduce((s, f) => s + f.added, 0)

  const planSteps: AffectPlanStep[] = useMemo(() => {
    const firstOpen = plan.findIndex((p) => !p[1])
    return plan.map(([title, done], idx) => ({
      id: `p-${idx}`,
      title,
      status: done === 1 ? "done" : done === 2 ? "skipped" : idx === firstOpen && item?.st === "run" ? "active" : "pending",
    }))
  }, [item?.st, plan])

  const pinnedTabs: { id: WorkbenchPinnedTab; label: string; icon: ReactNode; badge?: ReactNode }[] =
    view === "session"
      ? [
          { id: "session", label: t("views:item.workbench.tabs.session"), icon: <InfoIcon className="size-3.5" /> },
          {
            id: "git",
            label: t("views:item.workbench.tabs.git"),
            icon: <GitBranchIcon className="size-3.5" />,
            badge: totalAdd > 0 ? <span className="font-mono text-[10px] text-success">+{totalAdd}</span> : undefined,
          },
          ...(item
            ? [
                {
                  id: "outputs" as const,
                  label: t("views:item.workbench.tabs.outputs"),
                  icon: <PackageIcon className="size-3.5" />,
                  badge: item.outs.length > 0 ? <span className="rounded bg-muted px-1 font-mono text-[10px] text-muted-foreground">{item.outs.length}</span> : undefined,
                },
                {
                  id: "workflow" as const,
                  label: t("views:item.workbench.tabs.workflow"),
                  icon: <WorkflowIcon className="size-3.5" />,
                  badge: wfRun?.status === "running" ? <span className="size-1.5 rounded-full bg-blue" /> : undefined,
                },
                {
                  id: "deps" as const,
                  label: t("views:item.workbench.tabs.deps"),
                  icon: <NetworkIcon className="size-3.5" />,
                  badge: isBlocked ? <span className="rounded bg-attention/15 px-1 text-[10px] text-attention">!</span> : undefined,
                },
              ]
            : []),
        ]
      : [
          {
            id: "plan",
            label: t("views:item.workbench.tabs.plan"),
            icon: <ListChecksIcon className="size-3.5" />,
            badge: plan.length > 0 ? <span className="font-mono text-[10px] text-muted-foreground">{planDone}/{plan.length}</span> : undefined,
          },
          {
            id: "workflow",
            label: t("views:item.workbench.tabs.workflow"),
            icon: <WorkflowIcon className="size-3.5" />,
            badge: wfRun?.status === "running" ? <span className="size-1.5 rounded-full bg-blue" /> : undefined,
          },
          {
            id: "git",
            label: t("views:item.workbench.tabs.git"),
            icon: <GitBranchIcon className="size-3.5" />,
            badge: totalAdd > 0 ? <span className="font-mono text-[10px] text-success">+{totalAdd}</span> : undefined,
          },
          {
            id: "outputs",
            label: t("views:item.workbench.tabs.outputs"),
            icon: <PackageIcon className="size-3.5" />,
            badge: item && item.outs.length > 0 ? <span className="rounded bg-muted px-1 font-mono text-[10px] text-muted-foreground">{item.outs.length}</span> : undefined,
          },
          {
            id: "deps",
            label: t("views:item.workbench.tabs.deps"),
            icon: <NetworkIcon className="size-3.5" />,
            badge: isBlocked ? (
              <span className="rounded bg-attention/15 px-1 text-[10px] text-attention">!</span>
            ) : (item?.deps?.length ?? 0) + dependents.length > 0 ? (
              <span className="rounded bg-muted px-1 font-mono text-[10px] text-muted-foreground">
                {(item?.deps?.length ?? 0) + dependents.length}
              </span>
            ) : undefined,
          },
        ]

  const activeOpenTab = openTabs.find((x) => x.id === activeTab)
  const activeDiff = activeOpenTab?.kind === "diff" ? files.find((f) => f.path === activeOpenTab.diffPath) : null

  useEffect(() => {
    if (!activeOpenTab) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return
      const target = e.target as HTMLElement | null
      if (target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable)) return
      const hasOpenDialog = [...document.querySelectorAll<HTMLElement>('[role="dialog"], [role="alertdialog"]')].some(
        (el) => !el.hidden && el.offsetParent !== null && !el.closest("[hidden]"),
      )
      if (hasOpenDialog) return
      e.preventDefault()
      onCloseTab(activeOpenTab.id)
    }
    window.addEventListener("keydown", onKey)
    return () => window.removeEventListener("keydown", onKey)
  }, [activeOpenTab, onCloseTab])

  return (
    <div className="flex h-full min-h-0 flex-col bg-sidebar/55" data-workbench={view}>
      {/* Top tab strip */}
      <div className="flex h-12 shrink-0 items-center gap-1 border-b border-sidebar-border bg-background/85 px-2">
        <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto py-1 [scrollbar-width:none]" role="tablist">
          {pinnedTabs.map((tab) => {
            const on = activeTab === tab.id
            return (
              <button
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={on}
                aria-label={tab.label}
                data-workbench-tab={tab.id}
                data-seg={tab.id}
                onClick={() => onSelectTab(tab.id)}
                className={cn(
                  "inline-flex h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-lg px-2.5 type-footnote transition-colors",
                  on
                    ? "bg-card font-medium text-foreground shadow-xs ring-1 ring-border/70"
                    : "text-muted-foreground hover:bg-accent/70 hover:text-foreground",
                )}
              >
                {tab.icon}
                <span>{tab.label}</span>
                {tab.badge}
              </button>
            )
          })}

          {openTabs.length > 0 && <span className="mx-0.5 h-4 w-px shrink-0 bg-border" />}

          {openTabs.map((tab) => {
            const on = activeTab === tab.id
            return (
              <div
                key={tab.id}
                className={cn(
                  "inline-flex h-7 max-w-[172px] shrink-0 items-center gap-1 rounded-lg pl-2 pr-1 type-footnote transition-colors",
                  on
                    ? "bg-blue/10 font-medium text-blue ring-1 ring-blue/25"
                    : "bg-muted/65 text-muted-foreground hover:bg-accent hover:text-foreground",
                )}
              >
                <button
                  type="button"
                  onClick={() => onSelectTab(tab.id)}
                  className="inline-flex min-w-0 cursor-pointer items-center gap-1 truncate"
                >
                  {tab.kind === "diff" ? <FileDiffIcon className="size-3 shrink-0" /> : <FileTextIcon className="size-3 shrink-0" />}
                  <span className="truncate">{tab.title}</span>
                </button>
                <button
                  type="button"
                  onClick={() => onCloseTab(tab.id)}
                  aria-label={t("views:item.workbench.closeTab", { title: tab.title })}
                  className="flex size-4 shrink-0 cursor-pointer items-center justify-center rounded hover:bg-foreground/10"
                >
                  <XIcon className="size-3" />
                </button>
              </div>
            )
          })}
        </div>

        {onCollapse && (
          <Button
            size="icon-sm"
            variant="ghost"
            onClick={onCollapse}
            aria-label={t("views:item.workbench.collapse")}
            title={t("views:item.workbench.collapse")}
            className="size-7 shrink-0 text-muted-foreground"
            data-workbench-collapse
          >
            <PanelRightCloseIcon className="size-3.5" />
          </Button>
        )}
      </div>

      {/* Tab Body */}
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-4" data-workbench-body>
        {activeTab === "session" && sessionPanelSlot}

        {activeTab === "plan" && item && (
          <div className="flex flex-col gap-6" data-item-side>
            {planSteps.length > 0 ? (
              <div data-progress>
                <AgentPlan
                  title={t("views:item.workbench.plan.title")}
                  steps={planSteps}
                  status={item.st === "done" ? "done" : "running"}
                />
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
            ) : (
              <p className="type-callout text-muted-foreground">{t("views:item.workbench.plan.empty")}</p>
            )}

            {item.ss.length > 0 && (
              <section className="border-t border-border/50 pt-4">
                <div className="mb-2 flex items-center justify-between">
                  <span className="type-label text-tertiary">{t("views:item.workbench.plan.sessionsRelay")}</span>
                  <span className="type-footnote tabular-nums text-tertiary">
                    {t("views:item.workbench.plan.sessionsCount", { count: item.ss.length })}
                  </span>
                </div>
                <div className="flex flex-col gap-1">
                  {item.ss.map((sid) => {
                    const s = getSession(sid)
                    if (!s) return null
                    const on = sid === activeSessionId
                    return (
                      <button
                        key={sid}
                        type="button"
                        onClick={() => onSelectSession?.(sid)}
                        className={cn(
                          "-mx-2 flex cursor-pointer items-center gap-2.5 rounded-lg px-2 py-1.5 text-left transition-colors",
                          on ? "bg-accent/80 font-medium" : "hover:bg-accent/50",
                        )}
                      >
                        <Robot k={s.b ?? "steve"} size={24} />
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-1.5">
                            <span className="font-mono type-footnote text-tertiary">#{s.n}</span>
                            <span className="truncate type-callout text-foreground">{botName(s.b ?? "steve")}</span>
                            <Status s={s.st} sess className="ml-auto shrink-0" />
                          </div>
                          <div className="flex items-center gap-1.5 truncate type-footnote text-muted-foreground">
                            <HarnessMark harness={s.harness ?? s.h} className="size-3 shrink-0" />
                            <span className="truncate">{s.title || hm(s)}</span>
                          </div>
                        </div>
                        <ArrowUpRightIcon className="size-3.5 shrink-0 text-tertiary" />
                      </button>
                    )
                  })}
                </div>
              </section>
            )}

            {propertiesSlot && (
              <section className="border-t border-border/50 pt-4" data-details>
                <div className="mb-2.5 type-label text-tertiary">{t("views:item.workbench.plan.propsTitle")}</div>
                {propertiesSlot}
              </section>
            )}
          </div>
        )}

        {activeTab === "workflow" && (
          <WorkflowWorkbenchPane run={wfRun} loading={workflowLoading} />
        )}

        {activeTab === "git" && (
          <GitWorkbenchPane
            git={git}
            branchFallback={item?.branch ?? undefined}
            sessionIds={item?.ss ?? (activeSessionId ? [activeSessionId] : [])}
            onOpenDiffTab={onOpenDiffTab}
            onAttachRef={onAttachRef}
          />
        )}

        {activeTab === "outputs" && item && (
          <OutputsWorkbenchPane
            outs={item.outs}
            anns={item.anns as RAnnotation[]}
            onOpenOutput={(o) => onOpenOutputTab(o)}
          />
        )}

        {activeTab === "deps" && item && (
          <DepsWorkbenchPane item={item} dependents={dependents} />
        )}

        {activeOpenTab?.kind === "output" && activeOpenTab.out && item && (
          <EmbeddedOutputPreview
            item={item.id}
            outs={item.outs}
            anns={item.anns as RAnnotation[]}
            out={activeOpenTab.out}
            focus={activeOpenTab.focus}
            onOpenOther={(o, focus) => onOpenOutputTab(o, focus, activeOpenTab.id)}
            onReview={onReviewOutput}
            reviewLabel={reviewLabel}
          />
        )}

        {activeOpenTab?.kind === "diff" && activeDiff && (
          <DiffTabPreview file={activeDiff} branch={git?.branch ?? item?.branch} onAttachRef={onAttachRef} />
        )}
      </div>
    </div>
  )
}
