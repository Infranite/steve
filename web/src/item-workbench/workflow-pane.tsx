import { useMemo, useState } from "react"
import { cn } from "cn"
import { AlertCircleIcon, WorkflowIcon } from "lucide-react"
import { AgentLoop, type LoopBack, type LoopStep } from "@/components/affect/agent-loop-clean"
import { AgentMetroMap, type MetroLine, type MetroStation } from "@/components/affect/agent-metro-map-clean"
import { Button } from "@/components/ui/button"
import type { ItemWorkflowCall, ItemWorkflowRun } from "@/gen"
import { useT } from "@/i18n"
import { lookOf, Robot } from "@/robot"
import { botName } from "@/store"
import { Empty, go } from "@/ui"
import { WORKFLOW_CALL_LABEL_CLIP_CHARS, WORKFLOW_CALL_LABEL_MAX_CHARS } from "./constants"
import { loopLabels, metroLabels } from "./diagram-labels"
import { WorkflowSubtasks } from "./workflow-subtasks"

const MAX_PARALLEL_LANES = 4

function callLabel(c: ItemWorkflowCall): string {
  if (c.title?.trim()) return c.title.trim()
  return c.prompt_preview.length > WORKFLOW_CALL_LABEL_MAX_CHARS
    ? `${c.prompt_preview.slice(0, WORKFLOW_CALL_LABEL_CLIP_CHARS)}…`
    : c.prompt_preview
}

export function WorkflowWorkbenchPane({
  run,
  loading = false,
  error = null,
  onRetry,
  showSubtasks = false,
}: {
  run: ItemWorkflowRun | null
  loading?: boolean
  error?: string | null
  onRetry?: () => void
  showSubtasks?: boolean
}) {
  const t = useT()
  const [mode, setMode] = useState<"metro" | "loop">("metro")

  const attemptsByCall = useMemo(() => {
    const map = new Map<string, ItemWorkflowRun["attempts"]>()
    for (const a of run?.attempts ?? []) {
      const list = map.get(a.call_id) ?? []
      list.push(a)
      map.set(a.call_id, list)
    }
    return map
  }, [run])

  const { stations, lines, stationToChild } = useMemo(() => {
    if (!run || !run.calls.length) {
      return { stations: [] as MetroStation[], lines: [] as MetroLine[], stationToChild: new Map<string, string>() }
    }
    const workCalls = run.calls.filter((c) => !c.is_review)
    const reviewCalls = run.calls.filter((c) => c.is_review)
    const stList: MetroStation[] = [
      {
        id: "start",
        label: `v${run.active_script_version}`,
        col: 0,
        row: workCalls.length > 1 ? 1 : 0,
        detail: `${t(`views:item.workbench.workflow.status.${run.status}`)} · ${t("views:item.workbench.workflow.revision", { rev: run.run_revision })}`,
      },
    ]
    const childMap = new Map<string, string>()

    workCalls.forEach((c, idx) => {
      const atts = attemptsByCall.get(c.id) ?? []
      const latest = atts.at(-1)
      if (latest?.child_item_id) childMap.set(c.id, latest.child_item_id)
      const col = 1 + Math.floor(idx / MAX_PARALLEL_LANES)
      const row = idx % MAX_PARALLEL_LANES
      stList.push({
        id: c.id,
        label: callLabel(c),
        col,
        row,
        labelSide: row === 0 ? "above" : "below",
        status: c.status === "failed" ? "failed" : c.status === "queued" ? "waiting" : undefined,
        detail: [
          latest?.child_item_id,
          latest?.bot_id ? botName(latest.bot_id) : null,
          atts.length > 1 ? `#${atts.length}` : null,
          c.result_preview || latest?.child_progress || latest?.error_message || c.prompt_preview,
        ]
          .filter(Boolean)
          .join(" · "),
      })
    })

    const maxWorkCol = workCalls.length ? 1 + Math.floor((workCalls.length - 1) / MAX_PARALLEL_LANES) : 1
    const gateCol = maxWorkCol + 1
    if (reviewCalls.length) {
      reviewCalls.forEach((c, idx) => {
        const atts = attemptsByCall.get(c.id) ?? []
        const latest = atts.at(-1)
        if (latest?.child_item_id) childMap.set(c.id, latest.child_item_id)
        stList.push({
          id: c.id,
          label: callLabel(c),
          col: gateCol,
          row: idx,
          labelSide: idx === 0 ? "above" : "below",
          status: c.status === "failed" || c.review_approved === false ? "failed" : c.status === "queued" ? "waiting" : undefined,
          detail: [
            latest?.child_item_id,
            latest?.bot_id ? botName(latest.bot_id) : null,
            c.result_preview || latest?.child_progress || latest?.error_message || c.prompt_preview,
          ]
            .filter(Boolean)
            .join(" · "),
        })
      })
    } else {
      stList.push({
        id: "review-gate",
        label: t(`views:item.workbench.workflow.gate.${run.review_gate.status}`),
        col: gateCol,
        row: workCalls.length > 1 ? 1 : 0,
        status: run.review_gate.status === "blocked" ? "waiting" : undefined,
        detail:
          run.review_gate.status === "blocked"
            ? t(`views:item.workbench.workflow.gateFail.${run.review_gate.reason.code}`)
            : t(`views:item.workbench.workflow.gate.${run.review_gate.status}`),
      })
    }

    // Group calls into colored lines by Bot id (falling back to "coordinator").
    const byBot = new Map<string, ItemWorkflowCall[]>()
    for (const c of run.calls) {
      const botId = attemptsByCall.get(c.id)?.at(-1)?.bot_id || "steve"
      const list = byBot.get(botId) ?? []
      list.push(c)
      byBot.set(botId, list)
    }

    const tailId = reviewCalls[0]?.id ?? "review-gate"
    const mLines: MetroLine[] = [...byBot.entries()].map(([botId, calls]) => {
      const ids = ["start", ...calls.map((c) => c.id), ...(calls.some((c) => c.id === tailId) ? [] : [tailId])]
      const runningCall = calls.find((c) => c.status === "dispatched")
      const failedCall = calls.find((c) => c.status === "failed" || (c.is_review && c.review_approved === false))
      const lastDone = [...calls].reverse().find((c) => c.status === "completed" && !(c.is_review && c.review_approved === false))
      const at = failedCall?.id ?? runningCall?.id ?? lastDone?.id ?? ids[0]
      const status: MetroLine["status"] = failedCall
        ? "idle"
        : runningCall && run.status === "running"
          ? "running"
          : calls.every((c) => c.status === "completed" && !(c.is_review && c.review_approved === false))
            ? "done"
            : "idle"
      const latestAtt = calls.flatMap((c) => attemptsByCall.get(c.id) ?? []).at(-1)
      return {
        id: botId,
        name: botName(botId),
        color: lookOf(botId).color,
        model: latestAtt?.model ?? latestAtt?.harness ?? undefined,
        stations: ids,
        at,
        status,
        logo: <Robot k={botId} size={18} />,
      }
    })

    return { stations: stList, lines: mLines, stationToChild: childMap }
  }, [attemptsByCall, run, t])

  const { loopSteps, loopBacks } = useMemo(() => {
    if (!run) return { loopSteps: [] as LoopStep[], loopBacks: [] as LoopBack[] }
    const steps: LoopStep[] = run.calls.map((c) => {
      const atts = attemptsByCall.get(c.id) ?? []
      const latest = atts.at(-1)
      const botId = latest?.bot_id ?? "steve"
      const status: LoopStep["status"] =
        c.status === "failed" || (c.is_review && c.review_approved === false)
          ? "failed"
          : c.status === "completed"
            ? "done"
            : c.status === "dispatched"
              ? "running"
              : "queued"
      const dur = latest?.settled_at ? Math.max(0, latest.settled_at - latest.created_at) : undefined
      return {
        id: c.id,
        label: callLabel(c),
        status,
        agent: { id: botId, name: botName(botId), color: lookOf(botId).color },
        model: latest?.model ?? latest?.harness ?? undefined,
        summary: c.result_preview || latest?.child_progress || latest?.error_message || c.prompt_preview,
        time: dur,
      }
    })
    const backs: LoopBack[] = []
    for (const c of run.calls) {
      const atts = attemptsByCall.get(c.id) ?? []
      if (atts.length > 1) {
        const reasons = atts.map((a) => a.error_message || a.error_code).filter(Boolean) as string[]
        backs.push({
          from: c.id,
          to: c.id,
          count: atts.length - 1,
          label: `${atts.length}×`,
          reasons: reasons.length ? reasons : undefined,
        })
      }
    }
    return { loopSteps: steps, loopBacks: backs }
  }, [attemptsByCall, run])

  if (!run) {
    if (error && !loading) {
      return (
        <div className="flex flex-col items-center gap-2 py-8 text-center" data-workbench-workflow-error>
          <Empty
            compact
            icon={<AlertCircleIcon className="size-4 text-destructive" />}
            title={t("views:item.workbench.loadFailed")}
            sub={error}
          />
          {onRetry && (
            <Button size="sm" variant="outline" onClick={onRetry} data-workbench-retry="workflow">
              {t("common:action.retry")}
            </Button>
          )}
        </div>
      )
    }
    return (
      <div data-workbench-workflow-state={loading ? "loading" : "empty"}>
        <Empty
          compact
          icon={<WorkflowIcon className="size-4" />}
          title={loading ? t("common:state.loading") : t("views:item.workbench.workflow.emptyTitle")}
          sub={loading ? undefined : t("views:item.workbench.workflow.emptySub")}
        />
      </div>
    )
  }

  const gateDot =
    run.review_gate.status === "verified"
      ? "bg-success"
      : run.review_gate.status === "blocked"
        ? "bg-attention"
        : "bg-muted-foreground/45"

  return (
    <div className="flex flex-col gap-3.5" data-workbench-workflow={run.id}>
      <div className="flex flex-wrap items-center gap-2 border-b border-border/60 pb-2.5">
        <div className="inline-flex rounded-lg bg-muted p-0.5 type-footnote">
          {([
            ["metro", t("views:item.workbench.workflow.metro")],
            ["loop", t("views:item.workbench.workflow.loop")],
          ] as const).map(([k, label]) => (
            <button
              key={k}
              type="button"
              onClick={() => setMode(k)}
              className={cn(
                "cursor-pointer rounded-md px-2.5 py-1 transition-colors",
                mode === k ? "bg-card font-medium text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
              )}
            >
              {label}
            </button>
          ))}
        </div>

        <span className="type-footnote tabular-nums text-muted-foreground">
          {t("views:item.workbench.workflow.budget", {
            used: run.cycle_attempts_used,
            limit: run.cycle_attempts_limit,
            ver: run.active_script_version,
          })}
        </span>

        <span
          className="inline-flex items-center gap-1.5 type-footnote text-muted-foreground"
          data-wf-review-gate={run.review_gate.status}
        >
          <span className={cn("size-1.5 shrink-0 rounded-full", gateDot)} aria-hidden />
          {run.review_gate.status === "blocked"
            ? t(`views:item.workbench.workflow.gateFail.${run.review_gate.reason.code}`)
            : t(`views:item.workbench.workflow.gate.${run.review_gate.status}`)}
        </span>
      </div>

      {run.pause_reason && (
        <p className="type-footnote text-muted-foreground" data-wf-pause-reason>
          {t(`views:item.workbench.workflow.pauseReason.${run.pause_reason}`)}
        </p>
      )}

      {mode === "metro" ? (
        <AgentMetroMap
          title={`${t("views:item.workbench.tabs.workflow")} · ${t(`views:item.workbench.workflow.status.${run.status}`)}`}
          lines={lines}
          stations={stations}
          labels={metroLabels(t)}
          onSelect={(sel) => {
            if (sel && "station" in sel) {
              const childId = stationToChild.get(sel.station.id)
              if (childId) go(`#/items/${childId}`)
            }
          }}
        />
      ) : (
        <AgentLoop
          title={t("views:item.workbench.workflow.loop")}
          subtitle={t("views:item.workbench.workflow.budget", {
            used: run.cycle_attempts_used,
            limit: run.cycle_attempts_limit,
            ver: run.active_script_version,
          })}
          steps={loopSteps}
          loops={loopBacks}
          labels={loopLabels(t)}
        />
      )}

      <p className="type-footnote text-tertiary">{t("views:item.workbench.workflow.hint")}</p>

      {showSubtasks && <WorkflowSubtasks run={run} showHeader={false} />}
    </div>
  )
}
