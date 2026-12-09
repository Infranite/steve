import type { ItemWorkflowAttempt, ItemWorkflowCall, ItemWorkflowChildSession, ItemWorkflowRun } from "../gen/index.ts"
import { WORKFLOW_SUBTASK_TITLE_MAX_CHARS } from "./constants.ts"

export type WorkflowSubtaskStatus = "running" | "done" | "failed" | "waiting" | "queued" | "stopped" | "rejected"

export interface WorkflowSubtaskLiveItem {
  title?: string
  botId?: string
  st?: string
  progress?: string
  planDone?: number
  planTotal?: number
}

export interface WorkflowSubtaskLabels {
  botName: (botId: string) => string
  unassigned: string
  reviewTag: string
  reviewApproved: string
  reviewRejected: string
  attemptRetry: (n: number) => string
  planProgress: (done: number, total: number) => string
  waitingStatus: string
  callStatus: Record<ItemWorkflowCall["status"], string>
}

export interface WorkflowSubtaskModel {
  callId: string
  callStatus: ItemWorkflowCall["status"]
  title: string
  childItemId: string | null
  botId: string | null
  whoLabel: string
  model: string | null
  approach: string
  status: WorkflowSubtaskStatus
  progress: number | undefined
  stepText: string
  noteText: string
  durationMs: number | undefined
  planDone: number | undefined
  planTotal: number | undefined
  attemptCount: number
  isReview: boolean
  reviewApproved: boolean | null
  childSessions: ItemWorkflowChildSession[]
}

function clipTitle(raw: string): string {
  const single = raw.trim().replace(/\s+/g, " ")
  if (single.length <= WORKFLOW_SUBTASK_TITLE_MAX_CHARS) return single
  return `${single.slice(0, WORKFLOW_SUBTASK_TITLE_MAX_CHARS - 1)}…`
}

function deriveStatus(
  call: ItemWorkflowCall,
  latest: ItemWorkflowAttempt | undefined,
  liveChild: WorkflowSubtaskLiveItem | undefined,
): WorkflowSubtaskStatus {
  if (call.status === "completed") {
    return call.is_review && call.review_approved === false ? "rejected" : "done"
  }
  if (call.status === "failed") return "failed"
  if (call.status === "cancelled") return "stopped"
  if (call.status === "queued") return "queued"
  if (
    latest?.status === "blocked" ||
    liveChild?.st === "wait" ||
    liveChild?.st === "block"
  ) {
    return "waiting"
  }
  return "running"
}

function deriveProgress(
  status: WorkflowSubtaskStatus,
  planDone: number | undefined,
  planTotal: number | undefined,
): number | undefined {
  if (status === "done") return 1
  if (status === "queued") return 0
  if (status === "rejected" || status === "failed" || status === "stopped") return undefined
  if (planTotal !== undefined && planTotal > 0) {
    return Math.max(0, Math.min(1, (planDone ?? 0) / planTotal))
  }
  return undefined
}

/** Map `ItemWorkflowRun` calls + attempts + live child item snapshots into uniform subtask rows. */
export function buildWorkflowSubtaskModels(
  run: ItemWorkflowRun,
  resolveLiveItem: (childItemId: string) => WorkflowSubtaskLiveItem | undefined,
  labels: WorkflowSubtaskLabels,
  nowMs?: number,
): WorkflowSubtaskModel[] {
  const attemptsByCall = new Map<string, ItemWorkflowAttempt[]>()
  for (const att of run.attempts) {
    const list = attemptsByCall.get(att.call_id) ?? []
    list.push(att)
    attemptsByCall.set(att.call_id, list)
  }

  return run.calls.map((call) => {
    const atts = attemptsByCall.get(call.id) ?? []
    const latest = atts.at(-1)
    const childItemId = latest?.child_item_id ?? null
    const liveChild = childItemId ? resolveLiveItem(childItemId) : undefined

    const titleSource =
      call.title?.trim() ||
      liveChild?.title?.trim() ||
      latest?.child_title?.trim() ||
      call.prompt_preview
    const title = clipTitle(titleSource)

    const botId = latest?.bot_id?.trim() || liveChild?.botId?.trim() || null
    const whoLabel = botId ? labels.botName(botId) : call.status === "queued" ? "" : labels.unassigned
    const model = latest?.model ?? latest?.harness ?? null
    const phaseLabel = call.is_review ? labels.reviewTag : call.phase || null
    const retryLabel = atts.length > 1 ? labels.attemptRetry(atts.length) : null
    const approach = [whoLabel, phaseLabel, retryLabel].filter(Boolean).join(" · ")

    const hasLivePlan = liveChild?.planTotal !== undefined && liveChild.planTotal > 0
    const hasSnapPlan = latest?.child_plan_total !== undefined && latest.child_plan_total > 0
    const rawPlanTotal = hasLivePlan
      ? liveChild.planTotal
      : hasSnapPlan
        ? latest.child_plan_total
        : undefined
    const rawPlanDone =
      rawPlanTotal !== undefined
        ? (hasLivePlan ? liveChild?.planDone : latest?.child_plan_done) ?? 0
        : undefined

    const status = deriveStatus(call, latest, liveChild)
    const progress = deriveProgress(status, rawPlanDone, rawPlanTotal)

    const progressSummary =
      liveChild?.progress?.trim() || latest?.child_progress?.trim() || undefined
    const planSummary =
      rawPlanTotal !== undefined
        ? labels.planProgress(rawPlanDone ?? 0, rawPlanTotal)
        : undefined
    const stepText = progressSummary || planSummary || call.prompt_preview

    const statusLabel = status === "waiting"
      ? labels.waitingStatus
      : status === "rejected"
        ? labels.reviewRejected
        : labels.callStatus[call.status]
    let noteText: string
    if (call.status === "failed") {
      noteText =
        latest?.error_message?.trim() ||
        latest?.error_code?.trim() ||
        call.result_preview?.trim() ||
        labels.callStatus.failed
    } else if (call.is_review && call.review_approved !== undefined) {
      const summary = call.result_preview?.trim()
      if (call.review_approved) {
        noteText = summary ? `${labels.reviewApproved} · ${summary}` : labels.reviewApproved
      } else {
        noteText = summary || ""
      }
    } else if (call.status === "queued") {
      noteText = call.prompt_preview?.trim() || planSummary || ""
    } else {
      noteText =
        call.result_preview?.trim() ||
        progressSummary ||
        planSummary ||
        (status === "waiting" ? call.prompt_preview?.trim() || statusLabel : statusLabel)
    }

    const durationMs = latest
      ? latest.settled_at != null
        ? Math.max(0, latest.settled_at - latest.created_at)
        : status === "running" && nowMs !== undefined
          ? Math.max(0, nowMs - latest.created_at)
          : undefined
      : undefined

    return {
      callId: call.id,
      callStatus: call.status,
      title,
      childItemId,
      botId,
      whoLabel,
      model,
      approach,
      status,
      progress,
      stepText,
      noteText,
      durationMs,
      planDone: rawPlanDone,
      planTotal: rawPlanTotal,
      attemptCount: atts.length,
      isReview: call.is_review,
      reviewApproved: call.review_approved ?? null,
      childSessions: latest?.child_sessions ?? [],
    }
  })
}
