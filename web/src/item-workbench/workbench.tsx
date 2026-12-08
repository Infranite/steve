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
import { HarnessMark } from "@/components/harness-mark"
import { Button } from "@/components/ui/button"
import type { ItemGitResponse, ItemWorkflowResponse } from "@/gen"
import { useT } from "@/i18n"
import { lazyView } from "@/lazy"
import { Robot } from "@/robot"
import { botName, getSession, hm, type Item, type Out } from "@/store"
import { Status } from "@/ui"
import { totalItemRelations } from "./relations-count"
import { aggregateSessionFiles } from "./session-files"
import type { ComposerRefAttachment, OpenWorkbenchTab, WorkbenchPinnedTab } from "./state"

const ItemPlanView = lazyView(() => import("./plan-pane").then((m) => ({ default: m.ItemPlanView })))
const WorkflowWorkbenchPane = lazyView(() => import("./workflow-pane").then((m) => ({ default: m.WorkflowWorkbenchPane })))
const GitWorkbenchPane = lazyView(() => import("./git-pane").then((m) => ({ default: m.GitWorkbenchPane })))
const DiffTabPreview = lazyView(() => import("./git-pane").then((m) => ({ default: m.DiffTabPreview })))
const OutputsWorkbenchPane = lazyView(() => import("./outputs-pane").then((m) => ({ default: m.OutputsWorkbenchPane })))
const EmbeddedOutputPreview = lazyView(() => import("./outputs-pane").then((m) => ({ default: m.EmbeddedOutputPreview })))
const DepsWorkbenchPane = lazyView(() => import("./deps-pane").then((m) => ({ default: m.DepsWorkbenchPane })))

/**
 * T3 Code / Doubao Work style Right-Hand Multi-Tab Workbench.
 * Every heavy diagram/diff tab is loaded lazily via `lazyView` on demand.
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
  workflowError,
  onRetryWorkflow,
  git,
  gitLoading,
  gitError,
  onRetryGit,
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
  workflowError?: string | null
  onRetryWorkflow?: () => void
  git: ItemGitResponse | null
  gitLoading?: boolean
  gitError?: string | null
  onRetryGit?: () => void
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
    () => (git?.status === "ready" ? git.files : aggregateSessionFiles(item?.ss ?? (activeSessionId ? [activeSessionId] : []))),
    [activeSessionId, git, item?.ss],
  )
  const totalAdd = git?.status === "ready" ? git.total_added : files.reduce((s, f) => s + f.added, 0)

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
            ) : totalItemRelations(item, dependents) > 0 ? (
              <span className="rounded bg-muted px-1 font-mono text-[10px] text-muted-foreground">
                {totalItemRelations(item, dependents)}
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
    <div className="flex h-full min-h-0 flex-col bg-sidebar" data-workbench={view}>
      {/* Top tab strip */}
      <div className="flex h-12 shrink-0 items-center gap-1 border-b border-border bg-background/90 px-2">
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
            <ItemPlanView item={item} />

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
          <WorkflowWorkbenchPane run={wfRun} loading={workflowLoading} error={workflowError} onRetry={onRetryWorkflow} showSubtasks={view === "session"} />
        )}

        {activeTab === "git" && (
          <GitWorkbenchPane
            itemId={item?.id ?? null}
            resetKey={item?.id ?? activeSessionId ?? ""}
            git={git}
            loading={gitLoading}
            error={gitError}
            onRetry={onRetryGit}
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

        {activeOpenTab?.kind === "diff" && activeOpenTab.diffPath && (
          <DiffTabPreview
            itemId={item?.id ?? null}
            path={activeOpenTab.diffPath}
            file={activeDiff}
            head={git?.head ?? null}
            branch={git?.branch ?? item?.branch}
            gitStatus={git?.status ?? null}
            sessionIds={item?.ss ?? (activeSessionId ? [activeSessionId] : [])}
            onAttachRef={onAttachRef}
          />
        )}
      </div>
    </div>
  )
}
