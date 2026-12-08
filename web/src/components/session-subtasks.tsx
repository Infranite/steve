import { useMemo, useRef, useState } from "react"
import { cn } from "cn"
import { BotIcon, ChevronDownIcon, ChevronUpIcon, SquareIcon, TerminalIcon, WorkflowIcon } from "lucide-react"
import { ParallelAttempts, type Attempt, type PacLabels } from "@/components/affect/parallel-attempts-clean"
import { Button } from "@/components/ui/button"
import { useTick } from "@/components/work-trail"
import type { SessionSubtaskOrigin } from "@/gen/SessionSubtaskOrigin"
import type { SessionSubtaskSummary } from "@/gen/SessionSubtaskSummary"
import { useT } from "@/i18n"
import { clockDur, msDur } from "@/i18n/format"
import { toast } from "@/store"
import {
  COMPLETED_SUBTASKS_VISIBLE_MAX,
  isFoldableSubtaskStatus,
  partitionFoldableSubtasks,
  runGuardedCancel,
  SUBTASK_STATUS_DOT,
  toAttemptStatus,
  toSubtaskDotTone,
} from "./subtask-display"
import { subtaskOriginText, subtaskStatusText, subtaskUsageLines } from "./subtask-i18n"

const MS_TEN_SECONDS = 10_000
const fmtTime = (ms: number) => (ms < MS_TEN_SECONDS ? msDur(Math.max(0, ms)) : clockDur(Math.max(0, ms)))

function originIcon(origin: SessionSubtaskOrigin) {
  if (origin === "background_task") return <TerminalIcon className="size-3.5" />
  if (origin === "native_workflow") return <WorkflowIcon className="size-3.5" />
  return <BotIcon className="size-3.5" />
}

function clip(s: string | null | undefined, max = 140): string | undefined {
  const trimmed = s?.trim()
  if (!trimmed) return undefined
  return trimmed.length > max ? `${trimmed.slice(0, max - 1)}…` : trimmed
}

/**
 * Quiet unified session-layer subtask list (subagents, background tasks, native workflows) used
 * nested under item sessions and workflow child items.
 * - Matches #713 workflow subtasks' status dots, title + progress row rhythm.
 * - Always keeps active and failed subtasks visible; folds completed/cancelled items past 3.
 * - Shows UsageScope::Subtask breakdown in a tooltip on row hover only when explicitly reported.
 */
export function SessionSubtasks({
  subtasks,
  live = false,
  nested = true,
  className,
  onCancel,
  onSelect,
  selectedId = null,
  rowKey,
}: {
  subtasks: SessionSubtaskSummary[]
  live?: boolean
  nested?: boolean
  className?: string
  onCancel?: (subtaskId: string) => void | Promise<void>
  onSelect?: (subtaskId: string) => void
  selectedId?: string | null
  /** Optional React key disambiguator (e.g. `session_id:subtask.id`) keeping `data-session-subtask` as `subtask.id`. */
  rowKey?: (subtask: SessionSubtaskSummary) => string
}) {
  const t = useT()
  const [expanded, setExpanded] = useState(false)
  const [cancelling, setCancelling] = useState<Record<string, boolean>>({})
  const cancellingRef = useRef(new Set<string>())

  const anyActive = live && subtasks.some((s) => !isFoldableSubtaskStatus(s.status) && s.status !== "failed")
  const now = useTick(anyActive)

  const { visible, hiddenCount, totalFoldable } = useMemo(
    () => partitionFoldableSubtasks(subtasks, (s) => s.status, expanded, COMPLETED_SUBTASKS_VISIBLE_MAX),
    [expanded, subtasks],
  )

  const labels: Partial<PacLabels> = useMemo(
    () => ({
      working: t("core:subtask.status.running"),
      list: t("core:subtask.list"),
      status: {
        running: t("core:subtask.status.running"),
        done: t("core:subtask.status.done"),
        failed: t("core:subtask.status.failed"),
        waiting: t("core:subtask.status.needs_you"),
        queued: t("core:subtask.status.queued"),
        stopped: t("core:subtask.status.cancelled"),
      },
    }),
    [t],
  )

  if (!subtasks.length) return null

  const setCancelPending = (key: string, active: boolean) => {
    setCancelling((m) => {
      if (active) return { ...m, [key]: true }
      const next = { ...m }
      delete next[key]
      return next
    })
  }

  const subtaskIdByKey = new Map<string, string>()
  const attempts: Attempt[] = visible.map((s) => {
    const attemptKey = rowKey ? rowKey(s) : s.id
    subtaskIdByKey.set(attemptKey, s.id)
    const active = live && (s.status === "running" || s.status === "queued" || s.status === "needs_you")
    const status = toAttemptStatus(s.status, live || s.status !== "running")
    const originLabel = subtaskOriginText(s.origin, t)
    const statusText = subtaskStatusText(s.status, t)
    const approach = [originLabel, s.actor && s.actor !== s.title ? s.actor : undefined]
      .filter(Boolean)
      .join(" · ")
    const durMs =
      s.duration_ms != null && s.duration_ms >= 0
        ? s.duration_ms
        : active && s.started_at != null
          ? Math.max(0, now - s.started_at)
          : s.started_at != null && s.updated_at != null && s.updated_at > s.started_at
            ? s.updated_at - s.started_at
            : undefined
    const durText = durMs != null ? fmtTime(durMs) : ""
    const dotTone = toSubtaskDotTone(s.status)
    const statusFig = (
      <span className="inline-flex items-center gap-1.5">
        <span className={cn("size-1.5 shrink-0 rounded-full", SUBTASK_STATUS_DOT[dotTone])} aria-hidden />
        <span>{statusText}</span>
      </span>
    )
    const usageLines = subtaskUsageLines(s.usage, t)
    const hover = usageLines.length > 0
      ? (
        <span className="flex flex-col gap-0.5 tabular-nums" data-subtask-usage-hover={s.id}>
          {usageLines.map((line) => (
            <span key={line}>{line}</span>
          ))}
        </span>
      )
      : undefined
    const canCancel = !!onCancel && !!s.can_cancel && active
    return {
      id: attemptKey,
      name: s.title || originLabel,
      model: nested ? undefined : (s.model ?? undefined),
      approach,
      icon: originIcon(s.origin),
      status,
      progress: status === "done" ? 1 : status === "queued" ? 0 : status === "running" ? 0.55 : 0.75,
      step: clip(s.progress) || originLabel,
      note: clip(s.error) || clip(s.summary) || clip(s.progress) || statusText,
      figures: [statusFig, durText],
      hover,
      action: canCancel ? (
        <Button
          size="xs"
          variant="outline"
          className="shrink-0 whitespace-nowrap"
          disabled={!!cancelling[attemptKey]}
          data-subtask-cancel={s.id}
          onClick={(ev) => {
            ev.stopPropagation()
            void runGuardedCancel(
              attemptKey,
              cancellingRef.current,
              setCancelPending,
              () => onCancel(s.id),
              (err) => toast((err instanceof Error ? err.message : undefined) || t("core:error.generic")),
            )
          }}
        >
          <SquareIcon className="size-3" />
          {cancelling[attemptKey] ? t("core:subtask.cancelling") : t("core:subtask.cancel")}
        </Button>
      ) : undefined,
      attrs: {
        "data-session-subtask": s.id,
        "data-session-subtask-origin": s.origin,
        "data-session-subtask-status": s.status,
      },
    }
  })

  const hasAnyAction = attempts.some((a) => a.action !== undefined)
  const foldFooter = hiddenCount > 0 || (expanded && totalFoldable > COMPLETED_SUBTASKS_VISIBLE_MAX) ? (
    <button
      type="button"
      data-session-subtasks-fold={expanded ? "expanded" : "collapsed"}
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

  return (
    <div
      data-session-subtasks={subtasks.length}
      className={cn(
        "min-w-0",
        hasAnyAction ? "" : "[--ui-pac-act-min:0px]",
        className,
      )}
    >
      <ParallelAttempts
        pickable={false}
        nested={nested}
        header={null}
        attempts={attempts}
        labels={labels}
        selected={selectedId}
        onSelect={onSelect ? (a) => onSelect(subtaskIdByKey.get(a.id) ?? a.id) : undefined}
        footer={foldFooter}
      />
    </div>
  )
}
