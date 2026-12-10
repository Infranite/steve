/* Pure view-model helpers for typed automation/signal outcomes.
 * Kept DOM- and React-free so Node tests can verify every classification and aggregation rule directly. */
import type {
  BlockedSignalGroup,
  FlowSignalCounts,
  SignalBlocker,
  SignalOutcome,
  SignalRepairTarget,
  SignalSkipReason,
  SignalStats,
} from "../gen/index.ts"

export type SignalGroupKey =
  | "need"
  | "failed"
  | "blocked"
  | "item"
  | "digest"
  | "ignored_stale"
  | "ignored_rule"
  | "ignored"
  | "recorded"
  | "pending"

export const OUTCOME_GROUP_KEYS: readonly SignalGroupKey[] = [
  "need",
  "failed",
  "blocked",
  "item",
  "digest",
  "ignored_stale",
  "ignored_rule",
  "ignored",
  "recorded",
  "pending",
]

export const DEFAULT_OPEN_GROUPS: readonly SignalGroupKey[] = ["need", "failed", "blocked"]

export type SignalLike = {
  id: string
  group_key: string | null
  outcome: SignalOutcome
  outcome_label: string
  reason: string
  skip_reason?: SignalSkipReason | null
  blocker?: SignalBlocker | null
  flow?: { id: string; name: string; kind: string } | null
  received: number
}

export type SignalListLike = {
  stats: SignalStats
  by_flow: FlowSignalCounts[]
  blocked_groups: BlockedSignalGroup[]
  items: SignalLike[]
}

export const EMPTY_SIGNAL_STATS: SignalStats = {
  total: 0,
  need: 0,
  failed: 0,
  blocked: 0,
  item: 0,
  linked: 0,
  quiet: 0,
}

export function isSignalGroupKey(v: string | null | undefined): v is SignalGroupKey {
  return !!v && (OUTCOME_GROUP_KEYS as readonly string[]).includes(v)
}

/** Complete window counts from server-side full aggregation. */
export function signalStatsOf(list: Pick<SignalListLike, "stats"> | null | undefined): SignalStats {
  return list?.stats ?? EMPTY_SIGNAL_STATS
}

/** Per-flow `failed` and `blocked` counts across the full window (never truncated by `MAX_LIST`). */
export function flowCountsMap(list: Pick<SignalListLike, "by_flow"> | null | undefined): Map<string, { failed: number; blocked: number }> {
  const out = new Map<string, { failed: number; blocked: number }>()
  for (const row of list?.by_flow ?? []) {
    out.set(row.flow_id, { failed: row.failed, blocked: row.blocked })
  }
  return out
}

/** Deduplicated environment blockers across the full window from server-side aggregation. */
export function blockedGroupsOf(list: Pick<SignalListLike, "blocked_groups"> | null | undefined): BlockedSignalGroup[] {
  return list?.blocked_groups ?? []
}

export function repairActionKey(blocker: SignalBlocker | null | undefined): SignalRepairTarget {
  return blocker?.repair ?? "devices"
}

export function repairHrefFor(blocker: SignalBlocker | null | undefined, runtimeSetupHref: string): string {
  const target = repairActionKey(blocker)
  if (target === "connections") {
    return blocker?.adapter ? "#/auto/source/" + encodeURIComponent(blocker.adapter) : "#/settings/connections/accounts"
  }
  if (target === "models") return "#/settings/models"
  return runtimeSetupHref
}

export function signalGroupOf(s: Pick<SignalLike, "outcome" | "skip_reason">): SignalGroupKey {
  switch (s.outcome) {
    case "need": return "need"
    case "failed": return "failed"
    case "blocked": return "blocked"
    case "item":
    case "linked": return "item"
    case "digest": return "digest"
    case "ignored":
      if (s.skip_reason === "target_stale") return "ignored_stale"
      if (s.skip_reason === "rule_skipped") return "ignored_rule"
      return "ignored"
    case "recorded": return "recorded"
    case "pending": return "pending"
  }
}

export function signalDotOf(outcome: SignalOutcome): "wait" | "fail" | "prop" | "run" | "idle" {
  if (outcome === "need" || outcome === "blocked") return "wait"
  if (outcome === "failed") return "fail"
  if (outcome === "item" || outcome === "linked") return "prop"
  if (outcome === "pending") return "run"
  return "idle"
}

/** Concise one-line reason shown directly on a signal row without repeating its group header. */
export function signalInlineReason(s: Pick<SignalLike, "outcome" | "outcome_label" | "reason">, groupLabel?: string): string {
  const reason = (s.reason ?? "").trim()
  if (reason) return reason
  const label = (s.outcome_label ?? "").trim()
  if (!label) return ""
  if (groupLabel && label === groupLabel.trim()) return ""
  return label
}

/** Grouping key for batching identical signals into one row while keeping distinct skip/block reasons and targets separate. */
export function signalRowKey(s: Pick<SignalLike, "id" | "group_key" | "outcome" | "skip_reason" | "blocker">): string {
  const base = (s.group_key ? "g:" + s.group_key : "e:" + s.id) + "|" + s.outcome
  if (s.outcome === "ignored" && s.skip_reason) return base + "|" + s.skip_reason
  if (s.outcome === "blocked" && s.blocker) {
    return [
      base,
      s.blocker.kind,
      s.blocker.code,
      s.blocker.repair,
      s.blocker.adapter ?? "",
      s.blocker.harness ?? "",
      s.blocker.node ?? "",
    ].join("|")
  }
  return base
}

/** Server `outcome` query filter for fetching truncated rows of a top-level outcome group. */
export function groupOutcomeFilter(key: SignalGroupKey): string | null {
  switch (key) {
    case "need": return "need"
    case "failed": return "failed"
    case "blocked": return "blocked"
    case "item": return "item,linked"
    default: return null
  }
}

/** Full-window group header count when the server provides exact stats, avoiding 500-item truncation drift. */
export function groupCountOf(key: SignalGroupKey, visibleCount: number, stats: SignalStats | null): number {
  if (!stats) return visibleCount
  switch (key) {
    case "need": return Math.max(visibleCount, stats.need)
    case "failed": return Math.max(visibleCount, stats.failed)
    case "blocked": return Math.max(visibleCount, stats.blocked)
    case "item": return Math.max(visibleCount, stats.item + stats.linked)
    default: return visibleCount
  }
}

export type OutcomeGroupSlice<T extends SignalLike = SignalLike> = {
  key: SignalGroupKey
  items: T[]
  totalCount: number
  outcomeFilter: string | null
  needsFetch: boolean
}

/** Retains every outcome group that has either visible rows or a non-zero server-side total count,
 * flagging groups whose rows were truncated past the 500-item page cap for on-demand filtered fetch. */
export function visibleOutcomeGroups<T extends SignalLike>(
  items: T[],
  stats: SignalStats | null,
): OutcomeGroupSlice<T>[] {
  const out: OutcomeGroupSlice<T>[] = []
  for (const key of OUTCOME_GROUP_KEYS) {
    const groupItems = items.filter((s) => signalGroupOf(s) === key)
    const totalCount = groupCountOf(key, groupItems.length, stats)
    if (totalCount <= 0) continue
    const outcomeFilter = groupOutcomeFilter(key)
    out.push({
      key,
      items: groupItems,
      totalCount,
      outcomeFilter,
      needsFetch: !!outcomeFilter && groupItems.length < totalCount,
    })
  }
  return out
}
