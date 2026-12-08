import { useMemo, useState } from "react"
import { cn } from "cn"
import { ArrowUpRightIcon, CheckCircle2Icon, ChevronDownIcon, ChevronUpIcon, WorkflowIcon } from "lucide-react"
import { ParallelAttempts, type Attempt, type PacLabels } from "@/components/affect/parallel-attempts-clean"
import { SessionSubtasks } from "@/components/session-subtasks"
import {
  COMPLETED_SUBTASKS_VISIBLE_MAX,
  partitionFoldableSubtasks,
  SUBTASK_STATUS_DOT,
} from "@/components/subtask-display"
import { useTick } from "@/components/work-trail"
import { useViewKinds } from "@/data/sync"
import type { ItemWorkflowRun } from "@/gen"
import { useT } from "@/i18n"
import { clockDur, msDur } from "@/i18n/format"
import { Robot } from "@/robot"
import { botName, getItem } from "@/store"
import { go, ItemNo } from "@/ui"
import { buildWorkflowSubtaskModels, type WorkflowSubtaskLiveItem, type WorkflowSubtaskStatus } from "./workflow-subtasks-model"

const MS_TEN_SECONDS = 10_000
const fmtTime = (ms: number) => (ms < MS_TEN_SECONDS ? msDur(Math.max(0, ms)) : clockDur(Math.max(0, ms)))

const STATUS_DOT: Record<WorkflowSubtaskStatus, string> = {
  running: SUBTASK_STATUS_DOT.running,
  done: SUBTASK_STATUS_DOT.done,
  waiting: SUBTASK_STATUS_DOT.waiting,
  rejected: SUBTASK_STATUS_DOT.waiting,
  failed: SUBTASK_STATUS_DOT.failed,
  queued: SUBTASK_STATUS_DOT.queued,
  stopped: SUBTASK_STATUS_DOT.cancelled,
}

/**
 * Displays workflow-spawned child tasks directly on the parent item page (or workflow pane):
 * who is running each step, live progress, final structured/review result, and direct click-through.
 */
export function WorkflowSubtasks({
  run,
  onOpenWorkflow,
  showHeader = true,
  hideReviewGate = false,
  className,
}: {
  run: ItemWorkflowRun
  onOpenWorkflow?: () => void
  showHeader?: boolean
  hideReviewGate?: boolean
  className?: string
}) {
  const t = useT()
  const viewEpoch = useViewKinds(["item"])
  const [expanded, setExpanded] = useState(false)
  const anyActive = run.calls.some((c) => c.status === "dispatched")
  const now = useTick(anyActive)

  const labels = useMemo(
    () => ({
      botName,
      unassigned: t("views:item.workbench.workflow.unassigned"),
      reviewTag: t("views:item.workbench.workflow.reviewTag"),
      reviewApproved: t("views:item.workbench.workflow.reviewApproved"),
      reviewRejected: t("views:item.workbench.workflow.reviewRejected"),
      attemptRetry: (n: number) => t("views:item.workbench.workflow.attemptRetry", { n }),
      planProgress: (done: number, total: number) =>
        t("views:item.workbench.workflow.planProgress", { done, total }),
      waitingStatus: t("views:item.workbench.workflow.subtaskStatus.waiting"),
      callStatus: {
        queued: t("views:item.workbench.workflow.callStatus.queued"),
        dispatched: t("views:item.workbench.workflow.callStatus.dispatched"),
        completed: t("views:item.workbench.workflow.callStatus.completed"),
        failed: t("views:item.workbench.workflow.callStatus.failed"),
        cancelled: t("views:item.workbench.workflow.callStatus.cancelled"),
      },
    }),
    [t],
  )

  const models = useMemo(() => {
    void viewEpoch
    return buildWorkflowSubtaskModels(
      run,
      (childId): WorkflowSubtaskLiveItem | undefined => {
        const live = getItem(childId)
        if (!live) return undefined
        return {
          title: live.t,
          botId: live.b || undefined,
          st: live.st,
          progress: live.progress || undefined,
          planDone: live.planDone,
          planTotal: live.planTotal,
        }
      },
      labels,
      now,
    )
  }, [labels, now, run, viewEpoch])

  const childByCall = useMemo(() => {
    const map = new Map<string, string>()
    for (const m of models) {
      if (m.childItemId) map.set(m.callId, m.childItemId)
    }
    return map
  }, [models])

  const pacLabels: Partial<PacLabels> = useMemo(
    () => ({
      working: t("views:item.workbench.workflow.callStatus.dispatched"),
      list: t("views:item.workbench.workflow.subtasksTitle"),
      status: {
        running: t("views:item.workbench.workflow.callStatus.dispatched"),
        done: t("views:item.workbench.workflow.callStatus.completed"),
        failed: t("views:item.workbench.workflow.callStatus.failed"),
        waiting: t("views:item.workbench.workflow.subtaskStatus.waiting"),
        rejected: t("views:item.workbench.workflow.reviewRejected"),
        queued: t("views:item.workbench.workflow.callStatus.queued"),
        stopped: t("views:item.workbench.workflow.callStatus.cancelled"),
      },
    }),
    [t],
  )

  const { visible: visibleModels, hiddenCount, totalFoldable } = useMemo(
    () => partitionFoldableSubtasks(models, (m) => m.status, expanded, COMPLETED_SUBTASKS_VISIBLE_MAX),
    [expanded, models],
  )

  const attempts: Attempt[] = visibleModels.map((m) => {
    const durText = m.durationMs !== undefined ? fmtTime(m.durationMs) : ""
    const statusText = m.status === "waiting"
      ? labels.waitingStatus
      : m.status === "rejected"
        ? labels.reviewRejected
        : labels.callStatus[m.callStatus]
    const statusFig = (
      <span className="inline-flex items-center gap-1.5">
        <span className={cn("size-1.5 shrink-0 rounded-full", STATUS_DOT[m.status])} aria-hidden />
        <span>{statusText}</span>
      </span>
    )
    const linkAction = m.childItemId ? (
      <a
        href={`#/items/${m.childItemId}`}
        onClick={(ev) => ev.stopPropagation()}
        title={t("views:item.workbench.workflow.openChild", { id: m.childItemId })}
        data-wf-subtask-child={m.childItemId}
        className="inline-flex items-center gap-0.5 rounded-md px-1.5 py-0.5 type-footnote text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
      >
        <ItemNo id={m.childItemId} className="text-current" />
        <ArrowUpRightIcon className="size-3 shrink-0" aria-hidden />
      </a>
    ) : undefined
    const childRowKeys = new Map<object, string>()
    const seenRowKeys = new Set<string>()
    const childSubtasks = (m.childSessions ?? []).flatMap((cs) =>
      (cs.subtasks ?? []).map((subtask, idx) => {
        const entry = { ...subtask }
        const baseKey = `${cs.session_id}:${subtask.id}`
        const uniqueKey = seenRowKeys.has(baseKey) ? `${baseKey}:${idx}` : baseKey
        seenRowKeys.add(uniqueKey)
        childRowKeys.set(entry, uniqueKey)
        return entry
      }),
    )
    const childLive = (m.childSessions ?? []).some(
      (cs) => cs.status === "starting" || cs.status === "running" || cs.status === "waiting",
    ) || m.status === "running"
    const nestedChildren = childSubtasks.length > 0 ? (
      <div data-wf-subtask-sessions={m.childItemId ?? m.callId}>
        <SessionSubtasks
          subtasks={childSubtasks}
          live={childLive}
          nested
          rowKey={(subtask) => childRowKeys.get(subtask) ?? subtask.id}
        />
      </div>
    ) : undefined

    return {
      id: m.callId,
      name: m.title,
      approach: m.approach,
      icon: <Robot k={m.botId ?? "steve"} size={22} />,
      status: m.status,
      progress: m.progress,
      step: m.stepText,
      note: m.noteText,
      figures: [statusFig, durText],
      action: linkAction,
      children: nestedChildren,
      attrs: {
        "data-wf-subtask": m.callId,
        "data-wf-subtask-status": m.callStatus,
        "data-wf-subtask-state": m.status,
        ...(m.childItemId ? { "data-wf-subtask-item": m.childItemId } : {}),
      },
    }
  })

  if (!models.length) return null

  const doneCount = models.filter((m) => m.status === "done").length
  const hasAnyChildLink = childByCall.size > 0
  const foldFooter = hiddenCount > 0 || (expanded && totalFoldable > COMPLETED_SUBTASKS_VISIBLE_MAX) ? (
    <button
      type="button"
      data-wf-subtasks-fold={expanded ? "expanded" : "collapsed"}
      onClick={() => setExpanded((v) => !v)}
      className="mt-0.5 inline-flex cursor-pointer items-center gap-1 px-2 py-0.5 type-footnote text-muted-foreground transition-colors hover:text-foreground"
    >
      {expanded ? (
        <>
          <ChevronUpIcon className="size-3.5" aria-hidden />
          <span>{t("core:subtask.collapseCompleted")}</span>
        </>
      ) : (
        <>
          <ChevronDownIcon className="size-3.5" aria-hidden />
          <span>{t("core:subtask.moreCompleted", { count: hiddenCount })}</span>
        </>
      )}
    </button>
  ) : undefined
  const gateDot =
    run.review_gate.status === "verified"
      ? "bg-success"
      : run.review_gate.status === "blocked"
        ? "bg-attention"
        : "bg-muted-foreground/45"

  return (
    <section
      className={cn("flex min-w-0 flex-col gap-2.5", className)}
      data-wf-subtasks={run.id}
      data-wf-status={run.status}
    >
      {showHeader && (
        <div className="flex flex-wrap items-center gap-2 px-1">
          <WorkflowIcon className="size-3.5 shrink-0 text-tertiary" aria-hidden />
          <span className="type-label text-tertiary">
            {t("views:item.workbench.workflow.subtasksTitle")}
          </span>
          <span className="type-footnote tabular-nums text-tertiary" data-wf-subtasks-count>
            {t("views:item.workbench.workflow.subtasksCount", {
              done: doneCount,
              total: models.length,
            })}
          </span>
          <span className="type-footnote text-muted-foreground">
            · {t(`views:item.workbench.workflow.status.${run.status}`)}
          </span>
          {!hideReviewGate && run.review_gate.status !== "not_required" && (
            <span
              className="inline-flex items-center gap-1.5 type-footnote text-muted-foreground"
              data-wf-review-gate={run.review_gate.status}
            >
              <span aria-hidden>·</span>
              <span className={cn("size-1.5 shrink-0 rounded-full", gateDot)} aria-hidden />
              <span>
                {run.review_gate.status === "blocked"
                  ? t(`views:item.workbench.workflow.gateFail.${run.review_gate.reason.code}`)
                  : t(`views:item.workbench.workflow.gate.${run.review_gate.status}`)}
              </span>
            </span>
          )}
          {onOpenWorkflow && (
            <button
              type="button"
              onClick={onOpenWorkflow}
              data-wf-open-diagram
              className="ml-auto inline-flex cursor-pointer items-center gap-1 type-footnote text-muted-foreground transition-colors hover:text-foreground"
            >
              {t("views:item.workbench.workflow.viewDiagram")}
            </button>
          )}
        </div>
      )}

      {!hideReviewGate && run.pause_reason && (
        <p className="px-1 type-footnote text-muted-foreground" data-wf-pause-reason>
          {t(`views:item.workbench.workflow.pauseReason.${run.pause_reason}`)}
        </p>
      )}

      <div
        className={cn(
          "min-w-0",
          hasAnyChildLink ? "[--ui-pac-act-min:auto]" : "[--ui-pac-act-min:0px]",
        )}
      >
        <ParallelAttempts
          className="ui-pac--workflow"
          pickable={false}
          header={null}
          attempts={attempts}
          labels={pacLabels}
          footer={foldFooter}
          onSelect={(a) => {
            const target = childByCall.get(a.id)
            if (target) go(`#/items/${target}`)
          }}
        />
      </div>

      {run.status === "completed" && run.result_preview && (
        <div
          className="flex items-start gap-1.5 px-1 type-footnote text-muted-foreground"
          data-wf-run-result
        >
          <CheckCircle2Icon className="mt-0.5 size-3.5 shrink-0 text-success" aria-hidden />
          <p className="min-w-0 break-words">
            <span className="font-medium text-foreground/85">
              {t("views:item.workbench.workflow.runResult")}
            </span>{" "}
            · {run.result_preview}
          </p>
        </div>
      )}
    </section>
  )
}
