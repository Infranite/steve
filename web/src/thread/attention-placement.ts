/* Pure deterministic first-screen placement rules (`#1205`, plan §5.3).
 * Kept free of React, DOM, and i18n runtime imports so Node unit and property tests
 * exercise the exact production logic directly. */
import { isBannerEvent, isMeeting, onDay, plusDays, resolveTodayTz, todayKeyIn, type CalEvent } from "../calendar/model.ts"
import { itemState, type StateItem } from "../item-state.ts"
import { dueDay, goalExceptionRank, isGoalException, isOverdue, isSnoozed, sortSteveGoals, type Todo } from "../todos/model.ts"
import type { DecisionView } from "../gen/DecisionView.ts"
import type { SessionView } from "../gen/SessionView.ts"

/** Human working memory holds ~4 chunks, leaving 1 for surrounding context. */
export const DECIDE_VISIBLE_MAX = 3
/** Matches the morning brief section cap (`SECTION_MAX = 5`) across My to-dos / Running / Idle. */
export const MY_TODO_VISIBLE_MAX = 5
/** Cap visible Steve goals in `Left.Running` before overflow fold (`#1206` §6.5). */
export const STEVE_GOALS_VISIBLE_MAX = 3
/** Show at most 1 inline step preview per collapsed Steve goal (`#1206` §6.5). */
export const STEP_PREVIEW_PER_GOAL = 1
/** About one afternoon of meetings and deadlines in the Today panel before overflow fold. */
export const TODAY_UPCOMING_MAX = 6
/** Compact "Today · next" pointer shows at most 2 rows (overdue first, then upcoming). */
export const TODAY_UPCOMING_COMPACT = 2
/** Enough completed items to confirm momentum without turning the sidebar into a log. */
export const DONE_VISIBLE_MAX = 3
/** Absences shorter than one 30-minute meeting do not need recovery context in the away line. */
export const AWAY_SUMMARY_MIN_GAP_MS = 30 * 60 * 1000

export type PlacementSlot =
  | "Left.Decide"
  | "Left.Mine"
  | "Left.Running"
  | "Left.Idle"
  | "Left.DoneToday"
  | "Right.Overdue"
  | "Right.Upcoming"
  | "None"

export type PlacementItemInput = StateItem & {
  id: string
  arch?: boolean
  snoozeUntil?: number
  updated: number
}

export type PlacementThing =
  | {
      kind: "decision"
      decision: Pick<DecisionView, "kind" | "subject_type" | "status" | "tier" | "item_id">
      linkedItem?: { arch?: boolean; snoozeUntil?: number } | null
    }
  | { kind: "meeting"; event: CalEvent }
  | { kind: "todo"; todo: Todo }
  | {
      kind: "item"
      item: PlacementItemInput
      live: boolean
      hasOpenDecision?: boolean
    }
  | {
      kind: "session"
      session: Pick<SessionView, "item_id" | "status" | "busy">
      hasOpenDecision?: boolean
    }

export function isMemDecision(d: Pick<DecisionView, "kind" | "subject_type">): boolean {
  return d.kind === "confirm" && d.subject_type === "mem"
}

export function isStandaloneSessionActive(
  s: Pick<SessionView, "item_id" | "status" | "busy">,
): boolean {
  return !s.item_id && (s.status === "running" || s.status === "starting" || !!s.busy)
}

function isVisibleMeeting(e: CalEvent): boolean {
  return (
    e.calendar.scope !== "subscribed" &&
    e.status !== "cancelled" &&
    e.my_rsvp !== "declined" &&
    (isBannerEvent(e) || isMeeting(e))
  )
}

/** Places every first-screen thing into at most one deterministic slot in `tz`. */
export function placement(thing: PlacementThing, now: number, tz?: string | null): PlacementSlot {
  const resolvedTz = resolveTodayTz(tz)
  const today = todayKeyIn(now, resolvedTz)

  switch (thing.kind) {
    case "decision": {
      const { decision, linkedItem } = thing
      if (decision.status !== "open" || decision.tier !== "decide" || isMemDecision(decision)) {
        return "None"
      }
      if (linkedItem?.arch || (linkedItem?.snoozeUntil ?? 0) > now) {
        return "None"
      }
      return "Left.Decide"
    }

    case "meeting": {
      const { event } = thing
      if (!isVisibleMeeting(event)) return "None"
      if (!onDay(event, today, resolvedTz)) return "None"
      if (!isBannerEvent(event) && event.end_ms <= now) return "None"
      return "Right.Upcoming"
    }

    case "todo": {
      const { todo } = thing
      if (todo.assignee === "steve") {
        // Steve-assigned goals live exclusively in `Left.Running`; child steps and completed Steve goals stay out of personal owner buckets.
        if (todo.kind === "goal" && todo.state === "open" && !isSnoozed(todo, now)) {
          return "Left.Running"
        }
        return "None"
      }
      if (todo.state === "done") {
        const closedAt = todo.closed ?? todo.updated
        return closedAt && todayKeyIn(closedAt, resolvedTz) === today ? "Left.DoneToday" : "None"
      }
      if (todo.state !== "open" || isSnoozed(todo, now)) return "None"
      if (todo.kind === "goal") return "Left.Mine"
      if (isOverdue(todo, now, resolvedTz)) return "Right.Overdue"
      const dd = dueDay(todo, resolvedTz)
      const remindToday = todo.remind_at != null && todayKeyIn(todo.remind_at, resolvedTz) === today
      if (dd === today || remindToday) return "Right.Upcoming"
      return "Left.Mine"
    }

    case "item": {
      const { item, live, hasOpenDecision } = thing
      if (item.arch) return "None"
      const state = itemState(item, live)
      if (state.kind === "done") {
        return item.updated && todayKeyIn(item.updated, resolvedTz) === today ? "Left.DoneToday" : "None"
      }
      if (state.kind === "dropped") return "None"
      if ((item.snoozeUntil ?? 0) > now) return "None"
      if (hasOpenDecision) return "None"
      if (
        state.kind === "proposed" ||
        state.kind === "asking" ||
        state.kind === "failed" ||
        state.kind === "blocked" ||
        state.kind === "paused" ||
        (state.kind === "closing" && state.move === "you")
      ) {
        return "Left.Decide"
      }
      if (state.kind === "idle") return "Left.Idle"
      return "Left.Running"
    }

    case "session": {
      if (thing.hasOpenDecision) return "None"
      return isStandaloneSessionActive(thing.session) ? "Left.Running" : "None"
    }
  }
}

/** Tomorrow footer count only (meetings + open non-snoozed todos due tomorrow; never rows). */
export function countTomorrowItems(input: {
  events: readonly CalEvent[]
  todos: readonly Todo[]
  nowMs: number
  tz?: string | null
}): number {
  const resolvedTz = resolveTodayTz(input.tz)
  const tomorrow = plusDays(todayKeyIn(input.nowMs, resolvedTz), 1)
  let count = 0
  for (const e of input.events) {
    if (isVisibleMeeting(e) && onDay(e, tomorrow, resolvedTz)) count++
  }
  for (const td of input.todos) {
    if (td.assignee === "steve") continue
    if (td.kind !== "todo" || td.state !== "open" || isSnoozed(td, input.nowMs)) continue
    if (dueDay(td, resolvedTz) === tomorrow) count++
  }
  return count
}

export { goalExceptionRank, isGoalException, sortSteveGoals }

export const DEFAULT_COLLAPSED_SLOT_KEYS = ["running", "idle", "done"] as const

export type AttentionRowMetricSlot =
  | "decide"
  | "mine"
  | "running"
  | "idle"
  | "done_today"
  | "overdue"
  | "upcoming"

export function slotToMetricKey(slot: PlacementSlot): AttentionRowMetricSlot | null {
  switch (slot) {
    case "Left.Decide":
      return "decide"
    case "Left.Mine":
      return "mine"
    case "Left.Running":
      return "running"
    case "Left.Idle":
      return "idle"
    case "Left.DoneToday":
      return "done_today"
    case "Right.Overdue":
      return "overdue"
    case "Right.Upcoming":
      return "upcoming"
    case "None":
      return null
  }
}
