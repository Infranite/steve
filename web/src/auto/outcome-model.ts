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
  stats?: Partial<SignalStats> & { total: number; need: number; item: number; quiet: number }
  by_flow?: FlowSignalCounts[]
  blocked_groups?: BlockedSignalGroup[]
  items?: SignalLike[]
}

export function isSignalGroupKey(v: string | null | undefined): v is SignalGroupKey {
  return !!v && (OUTCOME_GROUP_KEYS as readonly string[]).includes(v)
}

/** Complete window counts: trusts server-side full aggregation and falls back to `items` only for legacy mocks. */
export function signalStatsOf(list: SignalListLike | null | undefined): SignalStats {
  const s = list?.stats
  const items = list?.items ?? []
  const count = (o: SignalOutcome) => items.filter((x) => x.outcome === o).length
  return {
    total: s?.total ?? items.length,
    need: s?.need ?? count("need"),
    failed: typeof s?.failed === "number" ? s.failed : count("failed"),
    blocked: typeof s?.blocked === "number" ? s.blocked : count("blocked"),
    item: s?.item ?? count("item"),
    linked: typeof s?.linked === "number" ? s.linked : count("linked"),
    quiet: s?.quiet ?? items.filter((x) => x.outcome === "ignored" || x.outcome === "digest" || x.outcome === "recorded").length,
  }
}

/** Per-flow `failed` and `blocked` counts across the full window (never truncated by `MAX_LIST`). */
export function flowCountsMap(list: SignalListLike | null | undefined): Map<string, { failed: number; blocked: number }> {
  const out = new Map<string, { failed: number; blocked: number }>()
  if (Array.isArray(list?.by_flow)) {
    for (const row of list.by_flow) {
      out.set(row.flow_id, { failed: row.failed, blocked: row.blocked })
    }
    return out
  }
  for (const s of list?.items ?? []) {
    const id = s.flow?.id
    if (!id) continue
    if (s.outcome !== "failed" && s.outcome !== "blocked") continue
    const cur = out.get(id) ?? { failed: 0, blocked: 0 }
    if (s.outcome === "failed") cur.failed += 1
    else cur.blocked += 1
    out.set(id, cur)
  }
  return out
}

function blockerKey(b: SignalBlocker | null | undefined, label: string): string {
  if (!b) return "label:" + label
  return [b.kind, b.code, b.repair, b.adapter ?? "", b.harness ?? "", b.node ?? ""].join("|")
}

/** Deduplicated environment blockers across the full window, sorted by count desc then latest desc. */
export function blockedGroupsOf(list: SignalListLike | null | undefined): BlockedSignalGroup[] {
  if (Array.isArray(list?.blocked_groups)) return list.blocked_groups
  const map = new Map<string, BlockedSignalGroup>()
  for (const s of list?.items ?? []) {
    if (s.outcome !== "blocked") continue
    const k = blockerKey(s.blocker, s.outcome_label)
    const prev = map.get(k)
    if (!prev) {
      map.set(k, {
        count: 1,
        label: s.outcome_label,
        reason: s.reason || undefined,
        blocker: s.blocker ?? null,
        latest: s.received,
      })
      continue
    }
    prev.count += 1
    if (s.received > prev.latest) {
      prev.latest = s.received
      if (s.outcome_label) prev.label = s.outcome_label
      if (s.reason) prev.reason = s.reason
    } else {
      if (!prev.label && s.outcome_label) prev.label = s.outcome_label
      if (!prev.reason && s.reason) prev.reason = s.reason
    }
  }
  return [...map.values()].sort((a, b) => b.count - a.count || b.latest - a.latest || a.label.localeCompare(b.label))
}

export function repairActionKey(blocker: SignalBlocker | null | undefined): SignalRepairTarget {
  return blocker?.repair ?? "devices"
}

export function repairHrefFor(blocker: SignalBlocker | null | undefined, runtimeSetupHref: string): string {
  const target = repairActionKey(blocker)
  if (target === "connections") {
    return blocker?.adapter ? "#/auto/source/" + encodeURIComponent(blocker.adapter) : "#/accounts"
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

/** Grouping key for batching identical signals into one row while keeping distinct skip/block reasons separate. */
export function signalRowKey(s: Pick<SignalLike, "id" | "group_key" | "outcome" | "skip_reason" | "blocker">): string {
  const base = (s.group_key ? "g:" + s.group_key : "e:" + s.id) + "|" + s.outcome
  if (s.outcome === "ignored" && s.skip_reason) return base + "|" + s.skip_reason
  if (s.outcome === "blocked" && s.blocker) return base + "|" + s.blocker.kind + ":" + s.blocker.code
  return base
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
