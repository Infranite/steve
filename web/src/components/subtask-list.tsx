/* Unified view for subagents, background tasks and harness-native workflows inside a session turn.
 * Renders only what the harness adapter actually reported — unknown usage stays omitted, and Cancel
 * is shown only when the adapter advertises per-subtask cancellation (`can_cancel`). */
import { useMemo, useRef, useState } from "react"
import { cn } from "cn"
import { BotIcon, ChevronDownIcon, ChevronUpIcon, SquareIcon, TerminalIcon, WorkflowIcon } from "lucide-react"
import { api, type RSubtaskOrigin, type RSubtaskUsage, type RSubtaskView } from "@/api"
import { ParallelAttempts, type Attempt, type PacLabels } from "@/components/affect/parallel-attempts-clean"
import { Markdown } from "@/components/markdown"
import {
  COMPLETED_SUBTASKS_VISIBLE_MAX,
  partitionFoldableSubtasks,
  runGuardedCancel,
  SUBTASK_STATUS_DOT,
  toAttemptStatus,
  toSubtaskDotTone,
  hasReportedSubtaskUsage,
} from "@/components/subtask-display"
import { subtaskOriginText, subtaskStatusText, subtaskUsageLines } from "@/components/subtask-i18n"
import { Button } from "@/components/ui/button"
import { Trail, useTick, type TrailItem } from "@/components/work-trail"
import { isActiveSubtaskStatus } from "@/data/transcript-model"
import { useT } from "@/i18n"
import { clockDur, msDur } from "@/i18n/format"
import { fmtN, fmtUsd } from "@/stats/format"
import { toast } from "@/store"

export type SubtaskEntry = {
  subtask: RSubtaskView
  started?: number
  ended?: number
  children: TrailItem[]
  latestChildLabel?: string
}

const SEC = 1000
const fmtTime = (ms: number) => (ms < 10 * SEC ? msDur(Math.max(0, ms)) : clockDur(Math.max(0, ms)))
const clip = (s: string | null | undefined, n = 120) => {
  if (!s) return undefined
  const one = s.replace(/```[\s\S]*?```/g, " ").replace(/[`*_>#|]/g, "").replace(/\s+/g, " ").trim()
  if (!one) return undefined
  return one.length > n ? one.slice(0, n) + "…" : one
}

function originIcon(origin: RSubtaskOrigin) {
  if (origin === "background_task") return <TerminalIcon className="size-3.5" strokeWidth={1.75} aria-hidden />
  if (origin === "native_workflow") return <WorkflowIcon className="size-3.5" strokeWidth={1.75} aria-hidden />
  return <BotIcon className="size-3.5" strokeWidth={1.75} aria-hidden />
}

function usageDetails(u: RSubtaskUsage | null | undefined, t: ReturnType<typeof useT>): string[] {
  if (!u || !hasReportedSubtaskUsage(u)) return []
  const parts = subtaskUsageLines(u, t)
  if (u.context_used != null && u.context_limit != null && u.context_limit > 0) {
    parts.push(t("core:subtask.contextUsed", { used: fmtN(u.context_used), size: fmtN(u.context_limit) }))
  }
  return parts
}

function hasDetails(e: SubtaskEntry): boolean {
  return e.children.length > 0 || !!e.subtask.summary || !!e.subtask.error || hasReportedSubtaskUsage(e.subtask.usage)
}

export function SubtaskList({
  sessionId,
  entries,
  live,
  readOnly = false,
}: {
  sessionId: string
  entries: SubtaskEntry[]
  live: boolean
  readOnly?: boolean
}) {
  const t = useT()
  const anyActive = live && entries.some((e) => isActiveSubtaskStatus(e.subtask.status))
  const now = useTick(anyActive)
  const defaultOpenId = useMemo(() => entries.find((e) => e.children.length > 0)?.subtask.id ?? null, [entries])
  const [selected, setSelected] = useState<string | null>(() => defaultOpenId)
  const [expanded, setExpanded] = useState(false)
  const [cancelling, setCancelling] = useState<Record<string, boolean>>({})
  const cancellingRef = useRef(new Set<string>())

  const { visible, hiddenCount, totalFoldable } = useMemo(
    () => partitionFoldableSubtasks(entries, (e) => e.subtask.status, expanded, COMPLETED_SUBTASKS_VISIBLE_MAX),
    [entries, expanded],
  )

  const handleCancel = (subtaskId: string) =>
    runGuardedCancel(
      subtaskId,
      cancellingRef.current,
      (key, active) => {
        setCancelling((m) => {
          if (active) return { ...m, [key]: true }
          const next = { ...m }
          delete next[key]
          return next
        })
      },
      async () => { await api.cancelSubtask(sessionId, subtaskId) },
      (err) => toast((err instanceof Error ? err.message : undefined) || t("core:error.generic")),
    )

  const labels: Partial<PacLabels> = useMemo(() => ({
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
  }), [t])

  const attempts: Attempt[] = visible.map((entry) => {
    const s = entry.subtask
    const active = live && isActiveSubtaskStatus(s.status)
    const status = toAttemptStatus(s.status, live)
    const originLabel = subtaskOriginText(s.origin, t)
    const statusText = subtaskStatusText(s.status, t)
    const approach = [
      originLabel,
      s.actor && s.actor !== s.title ? s.actor : undefined,
      entry.children.length > 0 ? t("core:subtask.steps", { count: entry.children.length }) : undefined,
    ].filter(Boolean).join(" · ")
    const durMs = s.duration_ms != null && s.duration_ms >= 0
      ? s.duration_ms
      : active && entry.started
        ? Math.max(0, now - entry.started)
        : entry.started && entry.ended && entry.ended > entry.started
          ? entry.ended - entry.started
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
          {usageLines.map((line) => <span key={line}>{line}</span>)}
        </span>
      )
      : undefined
    const canCancel = !readOnly && !!s.can_cancel && active
    return {
      id: s.id,
      name: s.title || originLabel,
      model: s.model ?? undefined,
      approach,
      icon: originIcon(s.origin),
      status,
      progress: status === "done" ? 1 : status === "queued" ? 0 : status === "running" ? 0.55 : 0.75,
      step: s.progress || entry.latestChildLabel || t("core:subtask.status.running"),
      note: s.error || clip(s.summary) || s.progress || statusText,
      figures: [statusFig, durText],
      hover,
      action: canCancel ? (
        <Button
          size="xs"
          variant="outline"
          className="shrink-0 whitespace-nowrap"
          disabled={!!cancelling[s.id]}
          data-subtask-cancel={s.id}
          onClick={(ev) => { ev.stopPropagation(); void handleCancel(s.id) }}
        >
          <SquareIcon className="size-3" />
          {cancelling[s.id] ? t("core:subtask.cancelling") : t("core:subtask.cancel")}
        </Button>
      ) : undefined,
      attrs: {
        "data-subtask-id": s.id,
        "data-subtask-origin": s.origin,
        "data-subtask-status": s.status,
      },
    }
  })

  const openEntry = selected ? entries.find((e) => e.subtask.id === selected && hasDetails(e)) : undefined
  const detailUsage = openEntry ? usageDetails(openEntry.subtask.usage, t) : []
  const foldFooter = hiddenCount > 0 || (expanded && totalFoldable > COMPLETED_SUBTASKS_VISIBLE_MAX) ? (
    <button
      type="button"
      data-subtasks-fold={expanded ? "expanded" : "collapsed"}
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

  const hasAnyAction = attempts.some((a) => a.action !== undefined)
  return (
    <div className={hasAnyAction ? "my-1 flex min-w-0 flex-col gap-1.5" : "my-1 flex min-w-0 flex-col gap-1.5 [--ui-pac-act-min:0px]"} data-subtasks={entries.length}>
      <ParallelAttempts
        pickable={false}
        header={null}
        attempts={attempts}
        labels={labels}
        formatCost={fmtUsd}
        selected={openEntry?.subtask.id ?? null}
        footer={foldFooter}
        onSelect={(a) => {
          const entry = entries.find((e) => e.subtask.id === a.id)
          if (!entry || !hasDetails(entry)) return
          setSelected((cur) => (cur === a.id ? null : a.id))
        }}
      />
      {openEntry && (
        <div className="ml-2 rounded-xl border border-border/70 bg-muted/35 px-3.5 py-2.5 anim-in" data-subtask-detail={openEntry.subtask.id}>
          <div className="mb-1.5 flex flex-wrap items-center gap-x-2 gap-y-1 type-footnote text-muted-foreground">
            <span className="font-medium text-foreground/90">{openEntry.subtask.title}</span>
            <span>· {subtaskOriginText(openEntry.subtask.origin, t)}</span>
            {openEntry.subtask.model && <span className="font-mono">{openEntry.subtask.model}</span>}
            {detailUsage.length > 0 && <span className="tabular-nums" data-subtask-usage>· {detailUsage.join(" · ")}</span>}
            <button
              type="button"
              onClick={() => setSelected(null)}
              className="ml-auto inline-flex items-center gap-0.5 text-muted-foreground hover:text-foreground"
            >
              <ChevronDownIcon className="size-3.5 rotate-180" />
              {t("core:session.collapse")}
            </button>
          </div>
          {openEntry.children.length > 0 && (
            <div className="mb-1.5" data-subtask-children={openEntry.children.length}>
              <Trail items={openEntry.children} live={live && isActiveSubtaskStatus(openEntry.subtask.status)} />
            </div>
          )}
          {openEntry.subtask.error && (
            <div className="rounded-lg bg-destructive/10 px-3 py-2 type-footnote text-destructive" data-subtask-error>
              {openEntry.subtask.error}
            </div>
          )}
          {openEntry.subtask.summary && (
            <div className="max-h-56 overflow-y-auto rounded-lg bg-card/70 px-3 py-2 type-callout text-foreground/90" data-subtask-result>
              <Markdown text={openEntry.subtask.summary} />
            </div>
          )}
        </div>
      )}
    </div>
  )
}
