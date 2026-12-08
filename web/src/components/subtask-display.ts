import type { AttemptStatus } from "./affect/parallel-attempts-clean"

/** Completed/cancelled subtasks beyond this count fold behind an expand toggle while active items stay visible. */
export const COMPLETED_SUBTASKS_VISIBLE_MAX = 3

export type SubtaskDotTone = "queued" | "running" | "waiting" | "done" | "failed" | "cancelled"

export const SUBTASK_STATUS_DOT: Record<SubtaskDotTone, string> = {
  queued: "bg-muted-foreground/45",
  running: "bg-blue",
  waiting: "bg-attention",
  done: "bg-success",
  failed: "bg-destructive",
  cancelled: "bg-muted-foreground/45",
}

export type SubtaskUsageFields = {
  input?: number | null
  output?: number | null
  cache_read?: number | null
  cache_write?: number | null
  reasoning?: number | null
  total_tokens?: number | null
  context_used?: number | null
  context_limit?: number | null
  cost?: { decimal: string; currency: string } | null
}

export type SubtaskUsageItem =
  | { kind: "inTokens" | "outTokens" | "cacheTokens" | "tokens" | "reasoningTokens"; n: string }
  | { kind: "cost"; text: string }

function formatCompactTokenCount(n: number): string {
  const a = Math.abs(n)
  if (a >= 1e9) return (n / 1e9).toFixed(a >= 1e10 ? 0 : 1).replace(/\.0$/, "") + "B"
  if (a >= 1e6) return (n / 1e6).toFixed(a >= 1e7 ? 0 : 1).replace(/\.0$/, "") + "M"
  if (a >= 1e3) return (n / 1e3).toFixed(a >= 1e4 ? 0 : 1).replace(/\.0$/, "") + "K"
  return String(Math.round(n * 10) / 10)
}

export function toSubtaskDotTone(status: string): SubtaskDotTone {
  switch (status) {
    case "running":
      return "running"
    case "done":
      return "done"
    case "needs_you":
    case "waiting":
    case "rejected":
      return "waiting"
    case "failed":
      return "failed"
    case "queued":
      return "queued"
    default:
      return "cancelled"
  }
}

export function toAttemptStatus(status: string, live = true): AttemptStatus {
  switch (status) {
    case "done":
      return "done"
    case "failed":
      return "failed"
    case "needs_you":
    case "waiting":
      return "waiting"
    case "rejected":
      return "rejected"
    case "queued":
      return "queued"
    case "cancelled":
    case "stopped":
      return "stopped"
    default:
      return live ? "running" : "stopped"
  }
}

export function isFoldableSubtaskStatus(status: string): boolean {
  return status === "done" || status === "cancelled" || status === "stopped"
}

/**
 * Keeps all non-completed items (running, queued, waiting, failed) visible at all times and folds
 * completed/cancelled entries beyond `limit` behind an expand toggle while preserving order.
 */
export function partitionFoldableSubtasks<T>(
  items: readonly T[],
  getStatus: (item: T) => string,
  expanded: boolean,
  limit = COMPLETED_SUBTASKS_VISIBLE_MAX,
): { visible: T[]; hiddenCount: number; totalFoldable: number } {
  const foldableIndices: number[] = []
  items.forEach((item, idx) => {
    if (isFoldableSubtaskStatus(getStatus(item))) foldableIndices.push(idx)
  })
  const totalFoldable = foldableIndices.length
  if (expanded || totalFoldable <= limit) {
    return { visible: [...items], hiddenCount: 0, totalFoldable }
  }
  const keepFoldable = new Set(foldableIndices.slice(-limit))
  const visible = items.filter((item, idx) => !isFoldableSubtaskStatus(getStatus(item)) || keepFoldable.has(idx))
  return { visible, hiddenCount: totalFoldable - limit, totalFoldable }
}

/** True only when the harness explicitly attributed UsageScope::Subtask tokens or cost; never estimates. */
export function hasReportedSubtaskUsage(usage: SubtaskUsageFields | null | undefined): boolean {
  if (!usage) return false
  return (
    usage.input != null ||
    usage.output != null ||
    usage.cache_read != null ||
    usage.cache_write != null ||
    usage.reasoning != null ||
    usage.total_tokens != null ||
    !!usage.cost?.decimal.trim()
  )
}

function formatReportedCost(cost: { decimal: string; currency: string }): string {
  const decimal = cost.decimal.trim()
  if (!decimal) return ""
  const currency = cost.currency.trim()
  const numeric = Number(decimal)
  if (!Number.isFinite(numeric)) return `${currency} ${decimal}`.trim()
  if (currency.toUpperCase() === "USD") {
    return `$${numeric < 0.01 && numeric > 0 ? numeric.toFixed(4) : numeric.toFixed(2)}`
  }
  return `${currency} ${decimal}`.trim()
}

export function formatSubtaskUsageItems(usage: SubtaskUsageFields | null | undefined): SubtaskUsageItem[] {
  if (!usage || !hasReportedSubtaskUsage(usage)) return []
  const items: SubtaskUsageItem[] = []
  if (usage.input != null) items.push({ kind: "inTokens", n: formatCompactTokenCount(usage.input) })
  if (usage.output != null) items.push({ kind: "outTokens", n: formatCompactTokenCount(usage.output) })
  const cache = (usage.cache_read ?? 0) + (usage.cache_write ?? 0)
  if (cache > 0) items.push({ kind: "cacheTokens", n: formatCompactTokenCount(cache) })
  if (usage.input == null && usage.output == null && usage.total_tokens != null) {
    items.push({ kind: "tokens", n: formatCompactTokenCount(usage.total_tokens) })
  }
  if (usage.reasoning != null && usage.reasoning > 0) {
    items.push({ kind: "reasoningTokens", n: formatCompactTokenCount(usage.reasoning) })
  }
  if (usage.cost?.decimal.trim()) items.push({ kind: "cost", text: formatReportedCost(usage.cost) })
  return items
}

/** Run a per-subtask cancel callback with re-entrancy guard, catching both sync throws and async rejections. */
export async function runGuardedCancel(
  key: string,
  inFlight: Set<string>,
  setPending: (key: string, active: boolean) => void,
  action: () => void | Promise<void>,
  onError: (err: unknown) => void,
): Promise<void> {
  if (inFlight.has(key)) return
  inFlight.add(key)
  setPending(key, true)
  try {
    await action()
  } catch (err) {
    onError(err)
  } finally {
    inFlight.delete(key)
    setPending(key, false)
  }
}
