/* Shared visual primitives for the first-screen two-column attention UI (`#1205`). */
import { useEffect, useRef, useState, type MouseEventHandler, type ReactNode } from "react"
import { cn } from "cn"
import { CheckIcon, ChevronDownIcon, XIcon } from "lucide-react"
import { calendarApi } from "@/api/calendar"
import { dayIn, hmIn, resolveTodayTz, type Agenda } from "@/calendar/model"
import type { BadgeTone } from "@/components/affect/badge-clean"
import type { GoalSummary, StepState, StepWaitRow } from "@/gen"
import { useT } from "@/i18n"
import { monthDayShort } from "@/i18n/format"
import { useHubEvents } from "@/store"
import { useTodos } from "@/todos/data"
import type { Todo } from "@/todos/model"

export type AccountBadgeInfo = {
  id: string
  label: string
  adapter: string
}

export function useMedia(query: string): boolean {
  const [matches, setMatches] = useState(() =>
    typeof window !== "undefined" ? window.matchMedia(query).matches : false,
  )
  useEffect(() => {
    const mq = window.matchMedia(query)
    const onChange = () => setMatches(mq.matches)
    onChange()
    mq.addEventListener("change", onChange)
    return () => mq.removeEventListener("change", onChange)
  }, [query])
  return matches
}

/** Quiet section header: `Name (count)` + horizontal rule spanning right + optional collapse chevron. */
export function SectionRuleHeader({
  label,
  count,
  collapsible = true,
  open = true,
  onToggle,
  stickyBg = "bg-sidebar",
  ruleClass = "bg-sidebar-border/80",
  className,
  toggleAttr,
  countAttr,
}: {
  label: ReactNode
  count?: ReactNode
  collapsible?: boolean
  open?: boolean
  onToggle?: () => void
  stickyBg?: string
  ruleClass?: string
  className?: string
  toggleAttr?: Record<string, string | undefined>
  countAttr?: Record<string, string | undefined>
}) {
  const inner = (
    <>
      <span className="shrink-0">{label}</span>
      {count != null && count !== "" && (
        <span className="shrink-0 font-normal tabular-nums text-tertiary" {...countAttr}>
          ({count})
        </span>
      )}
      <span className={cn("h-px min-w-3 flex-1", ruleClass)} aria-hidden />
      {collapsible && (
        <ChevronDownIcon
          className={cn(
            "size-3.5 shrink-0 text-tertiary transition-transform duration-150",
            !open && "-rotate-90",
          )}
          aria-hidden
        />
      )}
    </>
  )
  const baseClass = cn(
    "sticky top-0 z-10 flex h-8 w-full items-center gap-2 px-2.5 text-left type-label font-semibold text-foreground/85",
    stickyBg,
    collapsible && "transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
    className,
  )
  if (!collapsible || !onToggle) {
    return (
      <div className={baseClass} {...toggleAttr}>
        {inner}
      </div>
    )
  }
  return (
    <button
      type="button"
      onClick={onToggle}
      aria-expanded={open}
      className={baseClass}
      {...toggleAttr}
    >
      {inner}
    </button>
  )
}

/** Circular to-do check button; dashed outline when Steve inferred the to-do. */
export function TodoCheckButton({
  done = false,
  inferred = false,
  ariaLabel,
  onClick,
  testAttr,
}: {
  done?: boolean
  inferred?: boolean
  ariaLabel: string
  onClick: MouseEventHandler<HTMLButtonElement>
  testAttr?: Record<string, string | undefined>
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      aria-label={ariaLabel}
      className="relative z-10 -ml-0.5 flex size-5 items-center justify-center rounded focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      {...testAttr}
    >
      <span
        className={cn(
          "flex size-3.5 items-center justify-center rounded-full transition-colors",
          done
            ? "bg-success text-white"
            : cn(
                "border-[1.5px] hover:border-foreground/70",
                inferred ? "border-dashed border-tertiary" : "border-tertiary",
              ),
        )}
      >
        {done && <CheckIcon className="size-2.5" strokeWidth={3} />}
      </span>
    </button>
  )
}

/** Compact multi-account source indicator shown next to source icon when an adapter has >1 account. */
export function AccountIndicator({ account }: { account?: AccountBadgeInfo | null }) {
  if (!account) return null
  return (
    <span
      data-source-account={account.id}
      title={account.label}
      className="inline-flex h-4 max-w-[4.5rem] shrink-0 items-center truncate rounded bg-foreground/8 px-1 type-label leading-none text-foreground/75"
    >
      {account.label}
    </span>
  )
}

/** One-click dismissal for Steve-inferred to-dos ("Not mine"). */
export function NotMineButton({
  todoId,
  onClick,
}: {
  todoId: string
  onClick: () => void
}) {
  const t = useT()
  return (
    <button
      type="button"
      onClick={(e) => {
        e.preventDefault()
        e.stopPropagation()
        onClick()
      }}
      aria-label={t("pages:chatTodos.notMine")}
      title={t("pages:chatTodos.notMine")}
      data-todo-not-mine={todoId}
      className="relative z-10 flex size-5 shrink-0 items-center justify-center rounded text-tertiary transition-colors hover:bg-foreground/8 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    >
      <XIcon className="size-3" strokeWidth={2} />
    </button>
  )
}

/** Compact actor marker ("you" / "Steve") shared by Today checklist and Today · next rows. */
export function ActorTag({ actor }: { actor: "you" | "steve" }) {
  const t = useT()
  return (
    <span data-actor={actor} className="shrink-0 justify-self-end pl-1 text-right type-footnote text-tertiary">
      {t(actor === "steve" ? "pages:chatTodos.actorSteve" : "pages:chatTodos.actorYou")}
    </span>
  )
}

/** Mounted only when a workspace is active so standalone test fixtures without a workspace make no network calls. */
export function WorkspaceTodosReader({ onTodos }: { onTodos: (todos: Todo[] | null) => void }) {
  const shared = useTodos()
  useEffect(() => {
    onTodos(shared.todos)
  }, [shared.todos, shared.ver, onTodos])
  return null
}

/** Shared calendar range fetcher for `Today` checklist and compact `Today · next` views. */
export function CalendarRangeReader({
  from,
  to,
  userTz,
  onAgenda,
  onError,
  onLoaded,
}: {
  from: string
  to: string
  userTz: string
  onAgenda: (agenda: Agenda | null) => void
  onError: (err: string | null) => void
  onLoaded?: (loaded: boolean) => void
}) {
  const seqRef = useRef(0)
  const mountedRef = useRef(true)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const fetchRange = () => {
    const seq = ++seqRef.current
    calendarApi.events({ from, to }).then(
      (a) => {
        if (!mountedRef.current || seq !== seqRef.current) return
        onAgenda(a)
        onError(null)
        onLoaded?.(true)
      },
      (err) => {
        if (!mountedRef.current || seq !== seqRef.current) return
        onError((err as Error).message || "calendar error")
        onLoaded?.(true)
      },
    )
  }

  useEffect(() => {
    fetchRange()
  }, [from, to, userTz]) // eslint-disable-line react-hooks/exhaustive-deps

  useHubEvents(["calendar", "settings"], fetchRange, 400)
  return null
}

type TranslateFn = ReturnType<typeof useT>

export function stepStateBadgeTone(state: StepState): BadgeTone {
  switch (state.state) {
    case "stuck":
      return "danger"
    case "needs_owner":
      return "warning"
    case "done":
      return "success"
    case "running":
      return "info"
    default:
      return "neutral"
  }
}

export function stepStateDotClass(state: StepState): string {
  switch (state.state) {
    case "stuck":
      return "bg-destructive"
    case "needs_owner":
      return "bg-attention"
    case "done":
      return "bg-success"
    case "running":
      return "bg-blue"
    default:
      return "bg-tertiary/70"
  }
}

export function formatStepStateLabel(
  t: TranslateFn,
  state: StepState,
  waits: readonly StepWaitRow[],
  tz?: string | null,
  nowMs = Date.now(),
): string {
  switch (state.state) {
    case "not_started":
      return t("pages:chatTodos.steveGoal.stepState.not_started")
    case "running":
      return t("pages:chatTodos.steveGoal.stepState.running")
    case "waiting":
      return t("pages:chatTodos.steveGoal.stepState.waiting")
    case "needs_owner":
      return t("pages:chatTodos.steveGoal.stepState.needs_owner")
    case "stuck":
      return t("pages:chatTodos.steveGoal.stepState.stuck")
    case "waiting_until": {
      const zone = resolveTodayTz(tz)
      const sameDay = dayIn(state.value, zone) === dayIn(nowMs, zone)
      const time = sameDay
        ? hmIn(state.value, zone)
        : `${monthDayShort(state.value, zone)} ${hmIn(state.value, zone)}`
      return t("pages:chatTodos.steveGoal.stepState.waiting_until", { time })
    }
    case "waiting_on": {
      const party =
        waits.find((w) => w.wait.kind === "party" && w.wait.ref === state.value)?.label ||
        t("pages:chatTodos.steveGoal.unknownParty")
      return t("pages:chatTodos.steveGoal.stepState.waiting_on", { party })
    }
    case "done":
      return t("pages:chatTodos.steveGoal.stepState.done")
    case "cancelled":
      return t("pages:chatTodos.steveGoal.stepState.cancelled")
  }
}

export function formatStepDoneVia(
  t: TranslateFn,
  doneVia: string | null | undefined,
): string | null {
  switch (doneVia) {
    case "rule:item":
      return t("pages:chatTodos.steveGoal.doneVia.item")
    case "rule:decision":
      return t("pages:chatTodos.steveGoal.doneVia.decision")
    case "rule:time":
      return t("pages:chatTodos.steveGoal.doneVia.time")
    case "rule:party":
      return t("pages:chatTodos.steveGoal.doneVia.party")
    case "manual":
      return `✓ ${t("pages:chatTodos.steveGoal.stepState.done")}`
    default:
      return null
  }
}

export function goalSummaryExceptionBadge(
  t: TranslateFn,
  summary: Pick<GoalSummary, "stuck_count" | "needs_owner_count" | "cancelled_count">,
): { tone: BadgeTone; text: string; kind: "stuck" | "needs_owner" | "cancelled" } | null {
  if (summary.stuck_count > 0) {
    return { tone: "danger", text: t("pages:chatTodos.steveGoal.stuck"), kind: "stuck" }
  }
  if (summary.needs_owner_count > 0) {
    return {
      tone: "warning",
      text: t("pages:chatTodos.steveGoal.needsYou", { count: summary.needs_owner_count }),
      kind: "needs_owner",
    }
  }
  if (summary.cancelled_count > 0) {
    return { tone: "neutral", text: t("pages:chatTodos.steveGoal.cancelled"), kind: "cancelled" }
  }
  return null
}
