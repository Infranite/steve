/* Chat page left-hand global todos & attention column (`#1205` two-column first screen).
 * Renders exclusively from `placement()` via `chat-todos-model.ts` and `chat-right-model.ts`:
 * away summary line, Decide, compact "Today · next" (when right panel is closed),
 * Mine (always visible with truthful empty states), Running (collapsed), Idle (collapsed),
 * and Done today (at the bottom, collapsed by default). Also exports `<MobileAttentionStack>` for <1024px. */
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react"
import { cn } from "cn"
import {
  ArrowUpRightIcon,
  CalendarIcon,
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CircleCheckIcon,
  FileTextIcon,
  GitPullRequestIcon,
  ListTodoIcon,
  MessagesSquareIcon,
  MailIcon,
  PlugIcon,
  RadioIcon,
  SearchIcon,
  SquarePenIcon,
  SquareTerminalIcon,
  XIcon,
} from "lucide-react"
import { dateForName, hmIn, resolveTodayTz } from "@/calendar/model"
import { HarnessMark } from "@/components/harness-mark"
import { Badge } from "@/components/ui/badge"
import { inferredTodoBadgeLabel } from "@/digest/digest-rollup-card"
import { Button } from "@/components/ui/button"
import { Kbd } from "@/components/ui/kbd"
import { openDecisions, sessionViews } from "@/data/sync"
import { useRail } from "@/chat2"
import type { AttentionSinceResponse, DigestState, GoalLogEntry } from "@/gen"
import { useT } from "@/i18n"
import { decisionText } from "@/i18n/decision"
import { monthDayShort, span } from "@/i18n/format"
import { permissionQuestion } from "@/permission-question"
import { useWorkSummary } from "@/running-pill"
import { getItems, itemRunning, st, useShellSelector, useUserTimezone } from "@/store"
import { loadTodos, todosApi, useMinute } from "@/todos/data"
import { dueWhen, isExternalTodoLink, isOwnerRequestedTodo, type Goal, type Todo } from "@/todos/model"
import { AttentionNotedRows, formatClosedByLabel } from "@/todos/noted"
import { QuickAdd, complete, dropNotMine, useDueText } from "@/todos/parts"
import { openSheet, useScrollMore } from "@/ui"
import {
  DECIDE_VISIBLE_MAX,
  DONE_VISIBLE_MAX,
} from "./attention-placement"
import {
  AccountIndicator,
  ActorTag,
  NotMineButton,
  SectionRuleHeader,
  TodoCheckButton,
  WorkspaceTodosReader,
  formatStepDoneVia,
  formatStepStateLabel,
  goalSummaryExceptionBadge,
  stepStateDotClass,
} from "./attention-parts"
import type { TodayChecklistModel, TodayChecklistTime } from "./chat-right-model"
import {
  applyProjectFilterAndCap,
  buildChatTodoRows,
  DEFAULT_COLLAPSED_GROUPS,
  GROUP_VISIBLE_LIMIT,
  isProjectFilterExpired,
  readStoredProjectFilterEntry,
  reconcileProjectFilter,
  writeStoredProjectFilter,
  type ChatTodoGroupId,
  type ChatTodoRow,
  type ChatTodosSnapshot,
  type ChatTodoSourceKind,
  type ChatTodoTime,
  type ProjectFilter,
} from "./chat-todos-model"

const SOURCE_ICON: Record<ChatTodoSourceKind, typeof MailIcon> = {
  calendar: CalendarIcon,
  mail: MailIcon,
  chat: MessagesSquareIcon,
  github: GitPullRequestIcon,
  doc: FileTextIcon,
  session: SquareTerminalIcon,
  personal: ListTodoIcon,
  signal: RadioIcon,
  integration: PlugIcon,
}

function ProjectTag({ tag }: { tag: string }) {
  return (
    <span className="flex h-4 shrink-0 items-center rounded-[3px] bg-foreground/8 px-1 type-label font-mono leading-none text-foreground/70">
      {tag}
    </span>
  )
}

function SourceBadge({ row }: { row: ChatTodoRow }) {
  const t = useT()
  if (row.projectTag && row.projectName) {
    return (
      <span className="inline-flex min-w-0 shrink-0 items-center gap-1" data-chat-todo-project={row.projectId ?? ""}>
        <ProjectTag tag={row.projectTag} />
        <span className="max-w-[7.5rem] truncate">{row.projectName}</span>
      </span>
    )
  }
  const Icon = SOURCE_ICON[row.sourceKind] ?? MessagesSquareIcon
  const inferred =
    row.group === "todo" && row.todo && !row.isInferred && !isOwnerRequestedTodo(row.todo)
      ? inferredTodoBadgeLabel(t, row.todo.inferred_kind, row.todo.origin)
      : null
  const rawLabel = row.sourceLabel || t(`pages:chatTodos.source.${row.sourceKind}`)
  const label = inferred ? `${inferred} · ${rawLabel}` : rawLabel
  return (
    <span className="inline-flex min-w-0 shrink-0 items-center gap-1" data-chat-todo-source={row.sourceKind}>
      <Icon className="size-3 shrink-0 text-tertiary" strokeWidth={1.75} aria-hidden />
      <span className="max-w-[11rem] truncate">{label}</span>
    </span>
  )
}

function useRowTimeFormatter(tz: string) {
  const t = useT()
  const dueText = useDueText()
  return (time: ChatTodoTime, now: number): string => {
    switch (time.kind) {
      case "none":
        return ""
      case "minutes":
        return t("common:dur.minutes", { count: time.count })
      case "hm":
        return hmIn(time.at, tz)
      case "date":
        return monthDayShort(time.at, tz)
      case "span":
        return span(time.ms)
      case "due": {
        const ref = { due: time.due, due_date: time.dueDate }
        const w = dueWhen(ref, now, tz)
        if (!w) return ""
        if (w.rel === "today" && w.time) return t("pages:chatTodos.dueBy", { time: w.time })
        return dueText(ref, now, tz) ?? ""
      }
    }
  }
}

export function safeSessionStorage(): Storage | null {
  try {
    return typeof window !== "undefined" ? window.sessionStorage : null
  } catch {
    return null
  }
}

export type ChatTodosSummary = {
  todoIds: string[]
  todosReady: boolean
  counts: {
    decide: number
    mine: number
    running: number
    idle: number
    done_today: number
  }
}

function compactTimeLabel(time: TodayChecklistTime, t: ReturnType<typeof useT>): string {
  switch (time.kind) {
    case "overdue":
      return time.dueDay ? monthDayShort(dateForName(time.dueDay), "UTC") : t("pages:chatRight.today.overdue")
    case "all_day":
      return t("pages:chatRight.today.allDay")
    case "range":
      return `${time.startHm}–${time.endHm}`
    case "by_time":
      return t("pages:chatRight.today.dueBy", { time: time.hm })
    case "today":
      return t("pages:chatRight.today.dueToday")
  }
}

/** Single dismissible line at the top of the attention area when absent >= AWAY_SUMMARY_MIN_GAP_MS. */
export function AwayBanner({
  awaySince,
  dismissed,
  onDismiss,
}: {
  awaySince?: AttentionSinceResponse | null
  dismissed?: boolean
  onDismiss?: () => void
}) {
  const t = useT()
  if (!awaySince?.show || dismissed) return null
  const parts = [
    awaySince.done_count > 0 ? t("pages:chatTodos.awayDone", { count: awaySince.done_count }) : null,
    awaySince.new_todos_count > 0
      ? awaySince.inferred_todos_count > 0
        ? t("pages:chatTodos.awayNewTodosInferred", {
            count: awaySince.new_todos_count,
            inferred: awaySince.inferred_todos_count,
          })
        : t("pages:chatTodos.awayNewTodos", { count: awaySince.new_todos_count })
      : null,
    awaySince.new_decisions_count > 0
      ? t("pages:chatTodos.awayDecisions", { count: awaySince.new_decisions_count })
      : null,
  ].filter(Boolean)
  if (parts.length === 0) return null

  const prefix = t("pages:chatTodos.awayPrefix", { duration: span(awaySince.away_ms) })
  const summaryText = `${prefix}${prefix.endsWith(":") ? " " : ""}${parts.join(" · ")}`

  return (
    <div
      data-attention-away
      className="mx-2 mb-1.5 flex shrink-0 items-start gap-1.5 rounded-lg border border-sidebar-border/70 bg-background px-2.5 py-1.5 type-footnote text-muted-foreground shadow-[var(--sh-xs)]"
    >
      <span
        className="min-w-0 flex-1 line-clamp-2 break-words leading-snug"
        title={summaryText}
      >
        <span className="font-medium text-foreground">{prefix}</span>
        {prefix.endsWith(":") ? " " : null}
        <span>{parts.join(" · ")}</span>
      </span>
      <button
        type="button"
        onClick={onDismiss}
        aria-label={t("pages:chatTodos.awayDismiss")}
        data-attention-away-dismiss
        className="-mr-1 flex size-5 shrink-0 items-center justify-center rounded text-tertiary transition-colors hover:bg-foreground/8 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <XIcon className="size-3" />
      </button>
    </div>
  )
}

/** Compact "Today · next" pointer rendered only when the right Today panel is closed (1066 / 390 / collapsed). */
export function TodayCompactPointer({
  todayModel,
  calendarConnected,
  onOpenToday,
  className,
}: {
  todayModel: TodayChecklistModel
  calendarConnected: boolean
  onOpenToday?: () => void
  className?: string
}) {
  const t = useT()
  const totalCount = todayModel.overdue.length + todayModel.upcoming.length
  return (
    <section className={cn("mt-2", className)} data-chat-todos-today-next>
      <button
        type="button"
        onClick={onOpenToday}
        aria-label={t("pages:chatTodos.todayNextOpen")}
        data-chat-todos-today-next-trigger
        className="sticky top-0 z-10 flex h-8 w-full items-center gap-2 bg-sidebar px-2.5 text-left type-label font-semibold text-foreground/85 transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <span className="shrink-0">{t("pages:chatTodos.todayNext")}</span>
        {totalCount > 0 && (
          <span className="shrink-0 font-normal tabular-nums text-tertiary" data-chat-todos-today-next-count>
            ({totalCount})
          </span>
        )}
        <span className="h-px min-w-3 flex-1 bg-sidebar-border/80" aria-hidden />
        <ChevronRightIcon className="size-3.5 shrink-0 text-tertiary" aria-hidden />
      </button>

      <div className="flex flex-col">
        {todayModel.compactRows.length > 0 ? (
          todayModel.compactRows.map((row) => (
            <button
              key={row.key}
              type="button"
              onClick={onOpenToday}
              data-chat-todos-today-next-row={row.key}
              className="grid w-full grid-cols-[16px_minmax(0,1fr)_auto] items-center gap-x-2 rounded-lg px-2 py-[5px] text-left transition-colors hover:bg-sidebar-accent/70 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <span className="flex h-5 items-center justify-center" aria-hidden>
                {row.kind === "meeting" ? (
                  <span className="h-3.5 w-[3px] rounded-full bg-foreground/45" />
                ) : (
                  <span
                    className={cn(
                      "size-3 rounded-full border-[1.5px]",
                      row.isInferred ? "border-dashed border-tertiary" : "border-tertiary",
                    )}
                  />
                )}
              </span>
              <span className="flex min-w-0 items-baseline gap-2">
                <span
                  className={cn(
                    "shrink-0 font-mono type-footnote tabular-nums",
                    row.late ? "font-medium text-attention" : "text-muted-foreground",
                  )}
                >
                  {compactTimeLabel(row.time, t)}
                </span>
                <span className="min-w-0 flex-1 truncate type-callout font-medium text-foreground">
                  {row.title}
                </span>
              </span>
              <ActorTag actor={row.actor} />
            </button>
          ))
        ) : (
          <div className="px-2.5 py-1 type-footnote text-tertiary" data-chat-todos-today-next-empty>
            {!calendarConnected
              ? t("pages:chatRight.today.calendarUnavailable")
              : todayModel.tomorrowCount > 0
                ? `${t("pages:chatRight.today.empty")} · ${t("pages:chatRight.today.tomorrowCount", { count: todayModel.tomorrowCount })}`
                : t("pages:chatRight.today.empty")}
          </div>
        )}
      </div>
    </section>
  )
}

function MineEmptyState({
  filterKind,
  digestState,
  onAddTodo,
}: {
  filterKind: ProjectFilter["kind"]
  digestState?: DigestState | null
  onAddTodo?: () => void
}) {
  const t = useT()
  if (filterKind !== "all") {
    return (
      <div className="px-2.5 py-1.5 type-footnote text-tertiary" data-chat-todos-empty>
        {t("pages:chatTodos.emptyFiltered")}
      </div>
    )
  }
  if (digestState?.state === "unbound") {
    return (
      <div
        className="flex flex-wrap items-center gap-x-2 gap-y-1 px-2.5 py-1.5 type-footnote text-muted-foreground"
        data-chat-todos-digest-unbound
      >
        <span>{t("pages:chatTodos.emptyUnbound")}</span>
        <a
          href="#/auto/schedules"
          data-chat-todos-digest-setup
          className="font-medium text-foreground hover:underline"
        >
          {t("pages:chatTodos.emptyUnboundLink")} →
        </a>
      </div>
    )
  }
  if (digestState?.state === "paused") {
    return (
      <div
        className="px-2.5 py-1.5 type-footnote text-muted-foreground"
        data-chat-todos-digest-paused
      >
        {t("pages:chatTodos.emptyPaused", { reason: digestState.reason })}
      </div>
    )
  }
  return (
    <div
      className="flex flex-wrap items-center gap-x-2 gap-y-1 px-2.5 py-1.5 type-footnote text-tertiary"
      data-chat-todos-empty-mine
    >
      <span>{t("pages:chatTodos.emptyMine")}</span>
      {onAddTodo && (
        <button
          type="button"
          onClick={onAddTodo}
          data-chat-todos-empty-add
          className="font-medium text-muted-foreground hover:text-foreground hover:underline"
        >
          {t("pages:chatTodos.emptyMineAdd")}
        </button>
      )}
    </div>
  )
}

function SteveGoalRowItem({
  row,
  activeSelected,
  now,
  tz,
  expanded,
  logEntries,
  onToggleExpand,
  onSelect,
  onFirstAction,
}: {
  row: ChatTodoRow
  activeSelected: string | null
  now: number
  tz?: string | null
  expanded: boolean
  logEntries?: readonly GoalLogEntry[]
  onToggleExpand: (goalId: string, updated?: number, inlineLog?: GoalLogEntry[]) => void
  onSelect: (row: ChatTodoRow) => void
  onFirstAction?: () => void
}) {
  const t = useT()
  const sg = row.steveGoal!
  const selected = activeSelected === row.key
  const exceptionBadge = goalSummaryExceptionBadge(t, sg.summary)
  const dotClass =
    sg.stuckCount > 0
      ? "bg-destructive"
      : sg.needsYouCount > 0
        ? "bg-attention"
        : sg.cancelledCount > 0
          ? "bg-tertiary/70"
          : "bg-blue"
  const previewText = sg.previewStep?.text ?? ""
  const resolvedTz = resolveTodayTz(tz)
  const entries = (logEntries ?? row.todo?.goal_log ?? []).slice(-5).reverse()

  return (
    <div
      className={cn(
        "rounded-lg transition-colors",
        selected ? "bg-sidebar-accent" : "hover:bg-sidebar-accent/70",
      )}
      data-chat-todo-row={row.key}
      data-chat-todo-group={row.group}
      data-chat-todo-project-id={row.projectId ?? ""}
      data-chat-steve-goal={sg.goalId}
      data-selected={selected ? "true" : undefined}
    >
      <div className="group/row relative grid grid-cols-[16px_minmax(0,1fr)_auto] items-center gap-x-2 px-2 py-[5px]">
        <span className="flex h-5 items-center justify-center" aria-hidden>
          <span className={cn("size-2 rounded-full", dotClass)} />
        </span>

        <a
          href={row.href}
          aria-label={`${row.title} · ${sg.summary.done_steps}/${sg.summary.total_steps}`}
          onClick={(e) => {
            onFirstAction?.()
            onSelect(row)
            e.preventDefault()
          }}
          className="group/link min-w-0 text-left focus-visible:outline-none"
        >
          <span
            className="absolute inset-0 rounded-lg group-focus-visible/link:ring-2 group-focus-visible/link:ring-ring group-focus-visible/link:ring-inset"
            aria-hidden
          />
          <span className="block truncate type-callout font-medium text-foreground">
            {row.title}
          </span>
        </a>

        <span className="relative z-10 inline-flex items-center gap-1 justify-self-end pl-1">
          <span
            className="type-footnote tabular-nums text-tertiary"
            data-chat-todo-time
            data-todo-goal-progress=""
          >
            {sg.summary.done_steps}/{sg.summary.total_steps}
          </span>
          <button
            type="button"
            aria-expanded={expanded}
            aria-label={
              expanded
                ? t("pages:chatTodos.steveGoal.collapseSteps")
                : t("pages:chatTodos.steveGoal.expandSteps")
            }
            data-chat-goal-toggle={sg.goalId}
            onClick={(e) => {
              e.preventDefault()
              e.stopPropagation()
              onFirstAction?.()
              onToggleExpand(sg.goalId, row.todo?.updated, row.todo?.goal_log)
            }}
            className="flex size-5 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <ChevronRightIcon
              className={cn("size-3.5 transition-transform duration-150", expanded && "rotate-90")}
              aria-hidden
            />
          </button>
        </span>

        {(exceptionBadge || previewText || row.projectName) && (
          <>
            <span aria-hidden />
            <span className="col-span-2 flex min-w-0 items-center gap-1.5 type-footnote text-muted-foreground">
              {exceptionBadge && (
                <Badge
                  tone={exceptionBadge.tone}
                  size="sm"
                  className="shrink-0"
                  data-steve-goal-badge={exceptionBadge.kind}
                  data-steve-goal-stuck={exceptionBadge.kind === "stuck" ? "" : undefined}
                  data-steve-goal-needs-you={exceptionBadge.kind === "needs_owner" ? String(sg.needsYouCount) : undefined}
                  data-steve-goal-cancelled={exceptionBadge.kind === "cancelled" ? "" : undefined}
                >
                  {exceptionBadge.text}
                </Badge>
              )}
              {row.projectTag && row.projectName && !exceptionBadge && (
                <span className="inline-flex min-w-0 shrink-0 items-center gap-1">
                  <ProjectTag tag={row.projectTag} />
                </span>
              )}
              {previewText && (
                <span className="min-w-0 flex-1 truncate" data-steve-goal-preview={sg.goalId}>
                  {previewText}
                </span>
              )}
            </span>
          </>
        )}
      </div>

      {expanded && (
        <div
          className="ml-6 mr-2 mb-1.5 flex flex-col gap-1.5 border-l border-sidebar-border/80 pl-2.5 pt-0.5 pb-1"
          data-chat-goal-expanded={sg.goalId}
        >
          {sg.summary.steps.length === 0 ? (
            <div className="type-footnote text-tertiary">
              {t("pages:chatTodos.steveGoal.stepsEmpty")}
            </div>
          ) : (
            <ul className="flex flex-col gap-1">
              {sg.summary.steps.map((step) => {
                const doneText = formatStepDoneVia(t, step.done_via)
                const stateLabel = formatStepStateLabel(
                  t,
                  step.state,
                  step.waits,
                  resolvedTz,
                  now,
                )
                return (
                  <li
                    key={step.id}
                    className="flex min-w-0 items-baseline gap-1.5 type-footnote"
                    data-chat-goal-step={step.id}
                    data-step-state={step.state.state}
                  >
                    <span
                      className={cn(
                        "mt-1.5 size-1.5 shrink-0 rounded-full",
                        stepStateDotClass(step.state),
                      )}
                      aria-hidden
                    />
                    <span
                      className={cn(
                        "min-w-0 flex-1 truncate",
                        step.state.state === "done" || step.state.state === "cancelled"
                          ? "text-muted-foreground"
                          : "text-foreground",
                      )}
                    >
                      {step.text}
                    </span>
                    <span className="shrink-0 text-tertiary">
                      {doneText ?? stateLabel}
                    </span>
                  </li>
                )
              })}
            </ul>
          )}

          {entries.length > 0 && (
            <div className="mt-0.5 flex flex-col gap-0.5" data-chat-goal-log={sg.goalId}>
              <div className="type-label text-tertiary">
                {t("pages:chatTodos.steveGoal.logHeading")}
              </div>
              {entries.map((entry) => (
                <div
                  key={entry.id}
                  className="flex min-w-0 items-baseline gap-1.5 type-footnote text-muted-foreground"
                >
                  <span className="shrink-0 font-mono tabular-nums text-tertiary">
                    {hmIn(entry.at, resolvedTz)}
                  </span>
                  <span className="min-w-0 flex-1 truncate">{entry.summary}</span>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  )
}

function AttentionRowItem({
  row,
  variant = "default",
  activeSelected,
  now,
  tz,
  goalExpanded,
  goalLogs,
  onToggleGoal,
  formatTime,
  onSelect,
  onFirstAction,
}: {
  row: ChatTodoRow
  variant?: "default" | "folded" | "done"
  activeSelected: string | null
  now: number
  tz?: string | null
  goalExpanded?: boolean
  goalLogs?: Record<string, { updated: number; entries: GoalLogEntry[] }>
  onToggleGoal?: (goalId: string, updated?: number, inlineLog?: GoalLogEntry[]) => void
  formatTime: (time: ChatTodoTime, now: number) => string
  onSelect: (row: ChatTodoRow) => void
  onFirstAction?: () => void
}) {
  if (row.steveGoal && variant === "default") {
    return (
      <SteveGoalRowItem
        row={row}
        activeSelected={activeSelected}
        now={now}
        tz={tz}
        expanded={Boolean(goalExpanded)}
        logEntries={
          row.todo?.goal_log !== undefined
            ? row.todo.goal_log
            : goalLogs?.[row.steveGoal.goalId]?.entries
        }
        onToggleExpand={(goalId, updated, inlineLog) => onToggleGoal?.(goalId, updated, inlineLog)}
        onSelect={onSelect}
        onFirstAction={onFirstAction}
      />
    )
  }
  const t = useT()
  const selected = activeSelected === row.key
  const timeText = row.goalProgress
    ? `${row.goalProgress.done}/${row.goalProgress.total}`
    : formatTime(row.time, now)
  const rowLabel = [row.title, row.projectName ?? row.sourceLabel, timeText]
    .filter(Boolean)
    .join(" · ")
  const hasSourceLink = Boolean(row.sourceHref) && row.group === "todo"
  const sourceLabelText = row.sourceLabel || t(`pages:chatTodos.source.${row.sourceKind}`)

  return (
    <div
      className={cn(
        "group/row relative grid grid-cols-[16px_minmax(0,1fr)_auto] items-center gap-x-2 rounded-lg px-2 py-[5px] transition-colors hover:bg-sidebar-accent/70",
        selected && "bg-sidebar-accent",
      )}
      data-chat-todo-row={row.key}
      data-chat-todo-group={row.group}
      data-chat-todo-project-id={row.projectId ?? ""}
      data-chat-todo-folded={variant === "folded" ? "true" : undefined}
      data-selected={selected ? "true" : undefined}
    >
      {variant === "done" ? (
        <span className="flex h-5 items-center justify-center" aria-hidden>
          <CircleCheckIcon className="size-3.5 text-success" strokeWidth={2} />
        </span>
      ) : row.group === "todo" && row.todo ? (
        <TodoCheckButton
          inferred={row.isInferred}
          ariaLabel={t("pages:chatTodos.markDone")}
          onClick={() => {
            onFirstAction?.()
            void complete(row.todo!, true)
          }}
          testAttr={{ "data-chat-todo-complete": row.entityId }}
        />
      ) : (
        <span className="flex h-5 items-center justify-center" aria-hidden>
          <span
            className={cn(
              "size-2 rounded-full",
              row.group === "decide" ? "bg-attention" : row.group === "idle" ? "bg-tertiary/70" : "bg-blue",
            )}
          />
        </span>
      )}

      <a
        href={row.href}
        aria-label={rowLabel}
        onClick={(e) => {
          onFirstAction?.()
          onSelect(row)
          e.preventDefault()
        }}
        className="group/link min-w-0 text-left focus-visible:outline-none"
      >
        <span
          className="absolute inset-0 rounded-[inherit] group-focus-visible/link:ring-2 group-focus-visible/link:ring-ring group-focus-visible/link:ring-inset"
          aria-hidden
        />
        <span
          className={cn(
            "block truncate type-callout",
            variant === "done" ? "text-foreground/80" : "font-medium text-foreground",
          )}
        >
          {row.title}
        </span>
      </a>

      <span
        className={cn(
          "justify-self-end pl-1 text-right type-footnote tabular-nums",
          row.dueUrgent ? "font-medium text-attention" : "text-tertiary",
        )}
        data-chat-todo-time
        data-todo-goal-progress={row.goalProgress ? "" : undefined}
      >
        {timeText}
      </span>

      <span aria-hidden />
      <span className="flex min-w-0 items-center gap-1 type-footnote text-muted-foreground">
        {variant === "done" ? (
          <span className="min-w-0 truncate" data-chat-todo-done-by={row.doneBy ?? "item"}>
            ✓ {row.doneBy === "source"
              ? (formatClosedByLabel(t, row.doneLabel) ?? row.sourceLabel ?? t("pages:chatTodos.doneBySource"))
              : row.doneBy === "you"
                ? t("pages:chatTodos.doneByYou")
                : t("pages:chatTodos.doneByItem")}
            {row.projectName && ` · ${row.projectName}`}
          </span>
        ) : (
          <>
            {row.isInferred && (
              <>
                <span className="shrink-0 font-medium text-muted-foreground" data-chat-todo-inferred>
                  {t("pages:chatTodos.inferred")}
                </span>
                <span className="shrink-0 text-tertiary/70">·</span>
              </>
            )}
            {hasSourceLink && row.sourceHref ? (
              <a
                href={row.sourceHref}
                target={isExternalTodoLink(row.sourceHref) ? "_blank" : undefined}
                rel={isExternalTodoLink(row.sourceHref) ? "noopener noreferrer" : undefined}
                onClick={(e) => {
                  e.stopPropagation()
                  onFirstAction?.()
                }}
                data-chat-todo-source-link
                className="relative z-10 inline-flex min-w-0 shrink items-center gap-1 truncate hover:text-foreground hover:underline"
              >
                <SourceBadge row={row} />
              </a>
            ) : (
              <SourceBadge row={row} />
            )}
            <AccountIndicator account={row.sourceAccount} />
            {row.note && row.note !== sourceLabelText && (
              <>
                <span className="shrink-0 text-tertiary/70">·</span>
                <span className="min-w-0 truncate">{row.note}</span>
              </>
            )}
          </>
        )}
      </span>
      <span className="flex justify-end pl-1">
        {variant === "done" ? (
          (row.doneBy === "you" || row.doneBy === "source") && row.todo ? (
            <button
              type="button"
              onClick={(e) => {
                e.preventDefault()
                e.stopPropagation()
                onFirstAction?.()
                void complete(row.todo!, false)
              }}
              data-chat-todo-undo={row.entityId}
              className="relative z-10 shrink-0 rounded px-1 py-0.5 type-label text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              {t("pages:chatTodos.undoDone")}
            </button>
          ) : (
            row.harness && <HarnessMark harness={row.harness} className="size-3.5" aria-hidden />
          )
        ) : row.isInferred && row.todo ? (
          <NotMineButton
            todoId={row.entityId}
            onClick={() => {
              onFirstAction?.()
              void dropNotMine(row.todo!)
            }}
          />
        ) : (
          row.harness && <HarnessMark harness={row.harness} className="size-3.5" aria-hidden />
        )}
      </span>
    </div>
  )
}

function AttentionSectionsList({
  snapshot,
  filterKind,
  digestState,
  todayModel,
  calendarConnected,
  showTodayCompact,
  collapsedGroups,
  expandedGroups,
  expandedUrgent,
  activeSelected,
  now,
  tz,
  formatTime,
  onToggleCollapseGroup,
  onToggleExpandGroup,
  onToggleUrgentFold,
  onSelectRow,
  onOpenToday,
  onAddTodo,
  onFirstAction,
}: {
  snapshot: ChatTodosSnapshot
  filterKind: ProjectFilter["kind"]
  digestState?: DigestState | null
  todayModel?: TodayChecklistModel
  calendarConnected: boolean
  showTodayCompact: boolean
  collapsedGroups: ReadonlySet<ChatTodoGroupId>
  expandedGroups: ReadonlySet<ChatTodoGroupId>
  expandedUrgent: ReadonlySet<ChatTodoGroupId>
  activeSelected: string | null
  now: number
  tz?: string | null
  formatTime: (time: ChatTodoTime, now: number) => string
  onToggleCollapseGroup: (id: ChatTodoGroupId) => void
  onToggleExpandGroup: (id: ChatTodoGroupId) => void
  onToggleUrgentFold: (id: ChatTodoGroupId) => void
  onSelectRow: (row: ChatTodoRow) => void
  onOpenToday?: () => void
  onAddTodo?: () => void
  onFirstAction?: () => void
}) {
  const t = useT()
  const wsId = useShellSelector(() => st.workspace?.id ?? "")
  const [expandedGoals, setExpandedGoals] = useState<ReadonlySet<string>>(() => new Set())
  const [goalLogs, setGoalLogs] = useState<
    Record<string, { updated: number; entries: GoalLogEntry[] }>
  >({})
  const mountedRef = useRef(true)
  const wsIdRef = useRef(wsId)
  const inFlightRef = useRef<Map<string, number>>(new Map())
  const goalUpdatedRef = useRef<Map<string, number>>(new Map())

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  useEffect(() => {
    wsIdRef.current = wsId
    inFlightRef.current.clear()
    goalUpdatedRef.current.clear()
    setExpandedGoals(new Set())
    setGoalLogs({})
  }, [wsId])

  goalUpdatedRef.current.clear()
  for (const g of snapshot.groups) {
    for (const row of g.visibleRows) {
      if (row.steveGoal && row.todo) goalUpdatedRef.current.set(row.steveGoal.goalId, row.todo.updated)
    }
    for (const row of g.foldedUrgent) {
      if (row.steveGoal && row.todo) goalUpdatedRef.current.set(row.steveGoal.goalId, row.todo.updated)
    }
  }

  const fetchGoalLog = (goalId: string, expectedUpdated: number) => {
    if (inFlightRef.current.get(goalId) === expectedUpdated) return
    const reqWs = wsIdRef.current
    inFlightRef.current.set(goalId, expectedUpdated)
    todosApi.get(goalId).then(
      (detail) => {
        if (inFlightRef.current.get(goalId) === expectedUpdated) {
          inFlightRef.current.delete(goalId)
        }
        if (!mountedRef.current || wsIdRef.current !== reqWs) return
        if (detail.kind !== "goal" || detail.id !== goalId) return
        const latestUpdated = goalUpdatedRef.current.get(goalId)
        if (latestUpdated !== undefined && latestUpdated > expectedUpdated) return
        const entries = (detail as Goal).goal_log ?? []
        const storedUpdated = Math.max(detail.updated ?? expectedUpdated, expectedUpdated)
        setGoalLogs((prev) => ({
          ...prev,
          [goalId]: { updated: storedUpdated, entries },
        }))
      },
      () => {
        if (inFlightRef.current.get(goalId) === expectedUpdated) {
          inFlightRef.current.delete(goalId)
        }
      },
    )
  }

  useEffect(() => {
    if (expandedGoals.size === 0) return
    for (const g of snapshot.groups) {
      for (const row of [...g.visibleRows, ...g.foldedUrgent]) {
        const goalId = row.steveGoal?.goalId
        const todo = row.todo
        if (!goalId || !todo || !expandedGoals.has(goalId)) continue
        if (todo.goal_log !== undefined) continue
        const cached = goalLogs[goalId]
        if (!cached || cached.updated < todo.updated) {
          fetchGoalLog(goalId, todo.updated)
        }
      }
    }
  }, [wsId, expandedGoals, snapshot, goalLogs])

  const toggleGoal = (goalId: string, updated?: number, inlineLog?: GoalLogEntry[]) => {
    const opening = !expandedGoals.has(goalId)
    setExpandedGoals((prev) => {
      const next = new Set(prev)
      if (next.has(goalId)) next.delete(goalId)
      else next.add(goalId)
      return next
    })
    const targetUpdated = updated ?? 0
    const cached = goalLogs[goalId]
    if (opening && inlineLog === undefined && (!cached || cached.updated < targetUpdated)) {
      fetchGoalLog(goalId, targetUpdated)
    }
  }
  const hasDone = snapshot.doneTodayCount > 0
  const doneCollapsed = collapsedGroups.has("done")
  const doneExpanded = expandedGroups.has("done")
  const showDoneOverflowToggle =
    snapshot.doneOverflowCount > 0 || (doneExpanded && snapshot.doneTodayCount > DONE_VISIBLE_MAX)

  return (
    <>
      {snapshot.groups.map((g) => {
        const isMine = g.id === "todo"
        if (!isMine && !g.visibleRows.length && !g.foldedUrgent.length) {
          return (
            <div key={g.id} className="contents">
              {g.id === "decide" && showTodayCompact && todayModel && (
                <TodayCompactPointer
                  todayModel={todayModel}
                  calendarConnected={calendarConnected}
                  onOpenToday={onOpenToday}
                />
              )}
            </div>
          )
        }
        const collapsed = collapsedGroups.has(g.id)
        const urgentExpanded = expandedUrgent.has(g.id)
        const groupExpanded = expandedGroups.has(g.id)
        const capLimit = g.id === "decide" ? DECIDE_VISIBLE_MAX : GROUP_VISIBLE_LIMIT
        const hasOverflowToggle = g.overflowCount > 0 || (groupExpanded && g.totalMatching > capLimit)
        const foldNames = g.foldedUrgent
          .map((r) => (g.id === "decide" && r.urgentDetail ? `${r.title} · ${r.urgentDetail}` : r.title))
          .join(t("pages:listSep"))
        const foldText =
          g.id === "decide"
            ? t("pages:chatTodos.urgentDecide", { count: g.foldedUrgent.length, names: foldNames })
            : t("pages:chatTodos.urgentTodo", { count: g.foldedUrgent.length, names: foldNames })

        const countNode =
          g.totalMatching > 0 || g.foldedUrgent.length > 0 ? (
            <span data-chat-todos-group-count={g.id}>
              {g.totalMatching > 0 && g.totalMatching}
              {g.foldedUrgent.length > 0 && (
                <>
                  {g.totalMatching > 0 && " "}· {t("pages:chatTodos.groupCountOther", { count: g.foldedUrgent.length })}
                </>
              )}
            </span>
          ) : null

        return (
          <div key={g.id} className="contents">
            <section className="mt-2 first:mt-0" data-chat-todos-group={g.id}>
              <SectionRuleHeader
                label={t(`pages:chatTodos.group.${g.id}`)}
                count={countNode}
                open={!collapsed}
                onToggle={() => onToggleCollapseGroup(g.id)}
                toggleAttr={{ "data-chat-todos-group-toggle": g.id }}
              />

              {!collapsed && (
                <div>
                  {g.foldedUrgent.length > 0 && (
                    <button
                      type="button"
                      onClick={() => onToggleUrgentFold(g.id)}
                      aria-expanded={urgentExpanded}
                      data-chat-todos-urgent-fold={g.id}
                      className="mx-0.5 mb-0.5 flex w-[calc(100%-4px)] items-center gap-2 rounded-lg px-2 py-[5px] text-left type-footnote text-attention transition-colors hover:bg-attention/10"
                    >
                      <span className="flex w-4 shrink-0 justify-center" aria-hidden>
                        <span className="size-1.5 rounded-full bg-attention" />
                      </span>
                      <span className="min-w-0 flex-1 truncate">{foldText}</span>
                      <ChevronRightIcon
                        className={cn("ml-auto size-3 shrink-0 transition-transform duration-150", urgentExpanded && "rotate-90")}
                      />
                    </button>
                  )}

                  {urgentExpanded && g.foldedUrgent.length > 0 && (
                    <div
                      className="mb-1 rounded-lg bg-attention/[0.04] py-0.5"
                      data-chat-todos-urgent-expanded={g.id}
                    >
                      {g.foldedUrgent.map((row) => (
                        <AttentionRowItem
                          key={row.key}
                          row={row}
                          variant="folded"
                          activeSelected={activeSelected}
                          now={now}
                          formatTime={formatTime}
                          onSelect={onSelectRow}
                          onFirstAction={onFirstAction}
                        />
                      ))}
                    </div>
                  )}

                  {g.visibleRows.length > 0 ? (
                    g.visibleRows.map((row) => (
                      <AttentionRowItem
                        key={row.key}
                        row={row}
                        activeSelected={activeSelected}
                        now={now}
                        tz={tz}
                        goalExpanded={row.steveGoal ? expandedGoals.has(row.steveGoal.goalId) : false}
                        goalLogs={goalLogs}
                        onToggleGoal={toggleGoal}
                        formatTime={formatTime}
                        onSelect={onSelectRow}
                        onFirstAction={onFirstAction}
                      />
                    ))
                  ) : isMine && g.foldedUrgent.length === 0 ? (
                    <MineEmptyState
                      filterKind={filterKind}
                      digestState={digestState}
                      onAddTodo={onAddTodo}
                    />
                  ) : null}

                  {hasOverflowToggle && (
                    <button
                      type="button"
                      onClick={() => onToggleExpandGroup(g.id)}
                      aria-expanded={groupExpanded}
                      data-chat-todos-overflow={g.id}
                      className="mt-0.5 flex w-full items-center gap-2 rounded-lg px-2 py-[5px] text-left type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground"
                    >
                      <span className="w-4 shrink-0" aria-hidden />
                      <span className="min-w-0 truncate">
                        {groupExpanded
                          ? t("pages:chatTodos.overflowLess")
                          : t("pages:chatTodos.overflowMore", { count: g.overflowCount })}
                      </span>
                    </button>
                  )}

                  {isMine && <AttentionNotedRows workspace={wsId} compact />}
                </div>
              )}
            </section>

            {g.id === "decide" && showTodayCompact && todayModel && (
              <TodayCompactPointer
                todayModel={todayModel}
                calendarConnected={calendarConnected}
                onOpenToday={onOpenToday}
              />
            )}
          </div>
        )
      })}

      {hasDone && (
        <section className="mt-2" data-chat-todos-group="done">
          <SectionRuleHeader
            label={t("pages:chatTodos.group.done")}
            count={
              <span data-chat-todos-group-count="done">
                <span data-chat-todos-done-count>{snapshot.doneTodayCount}</span>
              </span>
            }
            open={!doneCollapsed}
            onToggle={() => onToggleCollapseGroup("done")}
            toggleAttr={{
              "data-chat-todos-group-toggle": "done",
              "data-chat-todos-done-toggle": "",
            }}
          />

          {!doneCollapsed && (
            <div data-chat-todos-done-list>
              {snapshot.visibleDoneToday.map((row) => (
                <AttentionRowItem
                  key={row.key}
                  row={row}
                  variant="done"
                  activeSelected={activeSelected}
                  now={now}
                  formatTime={formatTime}
                  onSelect={onSelectRow}
                  onFirstAction={onFirstAction}
                />
              ))}

              {showDoneOverflowToggle && (
                <button
                  type="button"
                  onClick={() => onToggleExpandGroup("done")}
                  aria-expanded={doneExpanded}
                  data-chat-todos-overflow="done"
                  className="mt-0.5 flex w-full items-center gap-2 rounded-lg px-2 py-[5px] text-left type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground"
                >
                  <span className="w-4 shrink-0" aria-hidden />
                  <span className="min-w-0 truncate">
                    {doneExpanded
                      ? t("pages:chatTodos.overflowLess")
                      : t("pages:chatTodos.overflowMore", { count: snapshot.doneOverflowCount })}
                  </span>
                </button>
              )}
            </div>
          )}
        </section>
      )}
    </>
  )
}

function useAttentionCollapseState() {
  const [collapsedGroups, setCollapsedGroups] = useState<ReadonlySet<ChatTodoGroupId>>(
    () => new Set(DEFAULT_COLLAPSED_GROUPS),
  )
  const [runningAutoOverride, setRunningAutoOverride] = useState<"auto" | "collapsed" | "open">("auto")
  const [expandedGroups, setExpandedGroups] = useState<ReadonlySet<ChatTodoGroupId>>(() => new Set())
  const [expandedUrgent, setExpandedUrgent] = useState<ReadonlySet<ChatTodoGroupId>>(() => new Set())

  const isRunningCollapsed = (runningHasException: boolean) =>
    runningAutoOverride === "auto"
      ? (runningHasException ? false : collapsedGroups.has("running"))
      : runningAutoOverride === "collapsed"

  const resolveCollapsedGroups = (runningHasException: boolean): ReadonlySet<ChatTodoGroupId> => {
    const next = new Set(collapsedGroups)
    if (isRunningCollapsed(runningHasException)) next.add("running")
    else next.delete("running")
    return next
  }

  const toggleCollapseGroup = (id: ChatTodoGroupId, runningHasException: boolean) => {
    if (id === "running") {
      setRunningAutoOverride(isRunningCollapsed(runningHasException) ? "open" : "collapsed")
      return
    }
    setCollapsedGroups((prev) => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  const toggleExpandGroup = (id: ChatTodoGroupId) => {
    setExpandedGroups((prev) => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  const toggleUrgentFold = (id: ChatTodoGroupId) => {
    setExpandedUrgent((prev) => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  return {
    expandedGroups,
    expandedUrgent,
    setExpandedUrgent,
    resolveCollapsedGroups,
    toggleCollapseGroup,
    toggleExpandGroup,
    toggleUrgentFold,
  }
}

export type ChatTodosPaneProps = {
  selectedKey?: string | null
  onSelectRow?: (row: ChatTodoRow) => void
  onSummary?: (summary: ChatTodosSummary) => void
  tz?: string
  todos?: Todo[] | null
  todayModel?: TodayChecklistModel
  calendarConnected?: boolean
  digestState?: DigestState | null
  awaySince?: AttentionSinceResponse | null
  awayDismissed?: boolean
  onDismissAway?: () => void
  onOpenToday?: () => void
  onFirstAction?: () => void
}

export function ChatTodosPane({
  selectedKey: controlledSelected,
  onSelectRow,
  onSummary,
  tz,
  todos: controlledTodos,
  todayModel,
  calendarConnected = true,
  digestState,
  awaySince,
  awayDismissed = false,
  onDismissAway,
  onOpenToday,
  onFirstAction,
}: ChatTodosPaneProps = {}) {
  const t = useT()
  const now = useMinute()
  const userTz = useUserTimezone()?.effective || ""
  const resolvedTz = resolveTodayTz(tz || userTz)
  const formatTime = useRowTimeFormatter(resolvedTz)
  const workVer = useWorkSummary()

  const wsId = useShellSelector(() => st.workspace?.id ?? null)
  const ready = useShellSelector(() => st.ready)
  const projects = useShellSelector(() => st.projects)
  const bots = useShellSelector(() => st.bots)
  const { railOpen } = useRail()
  const showTodayCompact = Boolean(todayModel) && !railOpen

  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const hasControlledTodos = controlledTodos !== undefined
  const todos = wsId ? (hasControlledTodos ? controlledTodos : wsTodos) : null

  const storage = safeSessionStorage()
  const [initialFilterEntry] = useState(() => readStoredProjectFilterEntry(storage, wsId, Date.now()))
  const [filter, setFilter] = useState<ProjectFilter>(initialFilterEntry.filter)
  const filterSetAtRef = useRef<number | null>(initialFilterEntry.savedAt)
  const [loadedWs, setLoadedWs] = useState<string | null>(wsId)

  useEffect(() => {
    if (loadedWs === wsId) return
    const entry = readStoredProjectFilterEntry(storage, wsId, Date.now())
    filterSetAtRef.current = entry.savedAt
    setLoadedWs(wsId)
    setFilter(entry.filter)
  }, [loadedWs, wsId, storage])

  const [menuOpen, setMenuOpen] = useState(false)
  const [addingTodo, setAddingTodo] = useState(false)
  const [internalSelected, setInternalSelected] = useState<string | null>(null)
  const {
    expandedGroups,
    expandedUrgent,
    setExpandedUrgent,
    resolveCollapsedGroups,
    toggleCollapseGroup,
    toggleExpandGroup,
    toggleUrgentFold,
  } = useAttentionCollapseState()

  const selectFilter = (next: ProjectFilter) => {
    const at = Date.now()
    filterSetAtRef.current = next.kind === "all" ? null : at
    setFilter(next)
    setExpandedUrgent(new Set())
    writeStoredProjectFilter(storage, wsId, next, at)
  }

  useEffect(() => {
    if (filter.kind === "all") return
    const checkExpiry = () => {
      const currentNow = Date.now()
      if (isProjectFilterExpired(filterSetAtRef.current, currentNow)) {
        filterSetAtRef.current = null
        setFilter({ kind: "all" })
        setExpandedUrgent(new Set())
        writeStoredProjectFilter(storage, wsId, { kind: "all" }, currentNow)
      }
    }
    checkExpiry()
    const onVis = () => {
      if (document.visibilityState === "visible") checkExpiry()
    }
    document.addEventListener("visibilitychange", onVis)
    return () => document.removeEventListener("visibilitychange", onVis)
  }, [now, filter.kind, storage, wsId])

  const activeSelected = controlledSelected !== undefined ? controlledSelected : internalSelected

  const triggerRef = useRef<HTMLButtonElement>(null)
  const clearRef = useRef<HTMLButtonElement>(null)
  const menuRef = useRef<HTMLDivElement>(null)
  const menuFocusTargetRef = useRef<"checked" | "first" | "last">("checked")
  const pendingTriggerFocusRef = useRef(false)
  const [scrollRef, scrollMore] = useScrollMore<HTMLDivElement>("y")

  useLayoutEffect(() => {
    if (menuOpen) {
      pendingTriggerFocusRef.current = false
      const items = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
      if (!items?.length) return
      const target = menuFocusTargetRef.current
      if (target === "first") {
        items[0]?.focus()
      } else if (target === "last") {
        items[items.length - 1]?.focus()
      } else {
        const checked = menuRef.current?.querySelector<HTMLButtonElement>('[role="menuitemradio"][aria-checked="true"]')
        ;(checked ?? items[0])?.focus()
      }
      return
    }
    if (pendingTriggerFocusRef.current) {
      pendingTriggerFocusRef.current = false
      triggerRef.current?.focus()
    }
  }, [menuOpen, filter.kind])

  useEffect(() => {
    if (!menuOpen) return
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node | null
      if (!target) return
      if (menuRef.current?.contains(target) || triggerRef.current?.contains(target) || clearRef.current?.contains(target)) {
        return
      }
      pendingTriggerFocusRef.current = false
      setMenuOpen(false)
    }
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault()
        pendingTriggerFocusRef.current = true
        setMenuOpen(false)
      }
    }
    document.addEventListener("pointerdown", onPointerDown)
    document.addEventListener("keydown", onKeyDown)
    return () => {
      document.removeEventListener("pointerdown", onPointerDown)
      document.removeEventListener("keydown", onKeyDown)
    }
  }, [menuOpen])

  const items = getItems()
  const decisions = openDecisions()
  const sessions = sessionViews()

  const built = useMemo(
    () =>
      buildChatTodoRows({
        decisions,
        items,
        sessions,
        todos,
        projects,
        bots,
        now,
        tz: resolvedTz,
        isItemRunning: itemRunning,
        labels: {
          formatDecisionQuestion: (d) => decisionText(d.question),
          cleanPermissionQuestion: permissionQuestion,
          draftReady: t("pages:chatTodos.draftReady"),
          sendFailed: t("thread:chanOut.failed"),
          sendUnknown: t("thread:chanOut.unknown"),
          stepText: (done, total) => t("pages:chatTodos.planStep", { done, total }),
          itemStateText: (kind) => t(`views:itemState.${kind}`),
          runningStateText: t("views:itemState.working"),
          idleNote: t("pages:chatTodos.idleNote"),
          orphanTitle: t("core:orphan.title"),
          noProject: t("common:state.none"),
        },
      }),
    [workVer, decisions, items, sessions, todos, projects, bots, now, resolvedTz, t],
  )

  useEffect(() => {
    if (!ready || loadedWs !== wsId || filter.kind !== "project") return
    const knownIds = new Set(built.projects.map((p) => p.id))
    const reconciled = reconcileProjectFilter(filter, knownIds)
    if (reconciled.kind === "all") {
      filterSetAtRef.current = null
      setFilter(reconciled)
      writeStoredProjectFilter(storage, wsId, reconciled, Date.now())
    }
  }, [ready, loadedWs, filter, built.projects, storage, wsId])

  const snapshot = useMemo(
    () => applyProjectFilterAndCap(built, filter, expandedGroups, GROUP_VISIBLE_LIMIT),
    [built, filter, expandedGroups],
  )
  const effectiveCollapsedGroups = resolveCollapsedGroups(snapshot.runningHasException)

  const selectedProject =
    filter.kind === "project"
      ? snapshot.projects.find((p) => p.id === filter.projectId) ?? null
      : null

  useEffect(() => {
    if (!onSummary) return
    onSummary({
      todoIds: (todos ?? []).map((td) => td.id),
      todosReady: !wsId || todos !== null,
      counts: {
        decide: built.decide.length,
        mine: built.todo.length,
        running: built.running.length,
        idle: built.idle.length,
        done_today: built.doneToday.length,
      },
    })
  }, [onSummary, todos, wsId, built.decide.length, built.todo.length, built.running.length, built.idle.length, built.doneToday.length])

  const moveMenuFocus = (delta: number) => {
    const menuItems = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
    if (!menuItems?.length) return
    const arr = Array.from(menuItems)
    const idx = arr.findIndex((el) => el === document.activeElement)
    const nextIdx = idx === -1 ? (delta > 0 ? 0 : arr.length - 1) : (idx + delta + arr.length) % arr.length
    arr[nextIdx]?.focus()
  }

  const openQuickAdd = () => {
    if (wsId && !todos) void loadTodos()
    setAddingTodo(true)
  }

  const hiddenTotal = snapshot.hiddenOtherProjects + snapshot.hiddenUnattached
  const hiddenLine =
    snapshot.hiddenOtherProjects > 0 && snapshot.hiddenUnattached > 0
      ? t("pages:chatTodos.hiddenBoth", {
          count: hiddenTotal,
          total: hiddenTotal,
          other: snapshot.hiddenOtherProjects,
          none: snapshot.hiddenUnattached,
        })
      : snapshot.hiddenOtherProjects > 0
        ? t("pages:chatTodos.hiddenOther", { count: hiddenTotal, total: hiddenTotal, other: snapshot.hiddenOtherProjects })
        : t("pages:chatTodos.hiddenNone", { count: hiddenTotal, total: hiddenTotal, none: snapshot.hiddenUnattached })

  const handleSelectRow = (row: ChatTodoRow) => {
    setInternalSelected(row.key)
    onSelectRow?.(row)
  }

  return (
    <aside
      aria-label={t("pages:chatTodos.paneLabel")}
      className="relative hidden h-full min-h-0 w-[280px] shrink-0 flex-col border-r border-sidebar-border bg-sidebar lg:flex xl:w-[300px]"
      data-chat-todos
    >
      {!hasControlledTodos && wsId && <WorkspaceTodosReader onTodos={setWsTodos} />}

      {/* Header: single "All projects" filter + New todo button */}
      <div className="flex h-13 shrink-0 items-center gap-1 px-3.5" data-chat-todos-header>
        {filter.kind === "all" ? (
          <button
            ref={triggerRef}
            type="button"
            onClick={() => {
              menuFocusTargetRef.current = "checked"
              setMenuOpen((o) => !o)
            }}
            onKeyDown={(e) => {
              if (e.key === "ArrowDown") {
                e.preventDefault()
                menuFocusTargetRef.current = "first"
                setMenuOpen(true)
              } else if (e.key === "ArrowUp") {
                e.preventDefault()
                menuFocusTargetRef.current = "last"
                setMenuOpen(true)
              }
            }}
            aria-haspopup="menu"
            aria-expanded={menuOpen}
            aria-label={t("pages:chatTodos.filterLabel")}
            data-chat-todos-filter-trigger
            data-filter-kind="all"
            className={cn(
              "-ml-1.5 flex h-7 min-w-0 items-center gap-1 rounded-md px-1.5 type-headline text-foreground transition-colors hover:bg-sidebar-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
              menuOpen && "bg-sidebar-accent",
            )}
          >
            <span className="truncate">{t("pages:chatTodos.allProjects")}</span>
            <ChevronDownIcon className="size-3.5 shrink-0 text-muted-foreground" />
          </button>
        ) : (
          <div
            className="flex h-7 min-w-0 max-w-[calc(100%-2.25rem)] items-center rounded-md bg-sidebar-accent pr-0.5 pl-1.5"
            data-chat-todos-filter-pill
          >
            <button
              ref={triggerRef}
              type="button"
              onClick={() => {
                menuFocusTargetRef.current = "checked"
                setMenuOpen((o) => !o)
              }}
              onKeyDown={(e) => {
                if (e.key === "ArrowDown") {
                  e.preventDefault()
                  menuFocusTargetRef.current = "first"
                  setMenuOpen(true)
                } else if (e.key === "ArrowUp") {
                  e.preventDefault()
                  menuFocusTargetRef.current = "last"
                  setMenuOpen(true)
                }
              }}
              aria-haspopup="menu"
              aria-expanded={menuOpen}
              aria-label={t("pages:chatTodos.filterLabel")}
              data-chat-todos-filter-trigger
              data-filter-kind={filter.kind}
              className="flex min-w-0 items-center gap-1 rounded-md type-footnote font-medium text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              {filter.kind === "project" && selectedProject ? (
                <>
                  <ProjectTag tag={selectedProject.tag} />
                  <span className="truncate">{selectedProject.name}</span>
                </>
              ) : (
                <>
                  <MessagesSquareIcon className="size-3 shrink-0 text-tertiary" strokeWidth={1.75} aria-hidden />
                  <span className="truncate">{t("pages:chatTodos.unattached")}</span>
                </>
              )}
              <ChevronDownIcon className="size-3 shrink-0 text-muted-foreground" />
            </button>
            <button
              ref={clearRef}
              type="button"
              onClick={() => {
                pendingTriggerFocusRef.current = true
                setMenuOpen(false)
                selectFilter({ kind: "all" })
              }}
              aria-label={t("pages:chatTodos.clearFilter")}
              data-chat-todos-filter-clear
              className="ml-0.5 flex size-5 shrink-0 items-center justify-center rounded text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <XIcon className="size-3" />
            </button>
          </div>
        )}

        <Button
          variant="ghost"
          size="icon-sm"
          className="ml-auto shrink-0 text-muted-foreground hover:text-foreground"
          aria-label={t("pages:chatTodos.newTodo")}
          aria-expanded={addingTodo}
          onClick={() => {
            if (wsId && !todos) void loadTodos()
            setAddingTodo((o) => !o)
          }}
          data-chat-todos-add
        >
          <SquarePenIcon className="size-4" />
        </Button>
      </div>

      {/* Filter dropdown bounded strictly within the left column */}
      {menuOpen && (
        <div
          ref={menuRef}
          role="menu"
          aria-label={t("pages:chatTodos.filterLabel")}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown") {
              e.preventDefault()
              moveMenuFocus(1)
            } else if (e.key === "ArrowUp") {
              e.preventDefault()
              moveMenuFocus(-1)
            } else if (e.key === "Home") {
              e.preventDefault()
              const menuItems = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
              menuItems?.[0]?.focus()
            } else if (e.key === "End") {
              e.preventDefault()
              const menuItems = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
              if (menuItems?.length) menuItems[menuItems.length - 1]?.focus()
            } else if (e.key === "Escape") {
              e.preventDefault()
              e.stopPropagation()
              pendingTriggerFocusRef.current = true
              setMenuOpen(false)
            } else if (e.key === "Tab") {
              pendingTriggerFocusRef.current = false
              setMenuOpen(false)
            }
          }}
          data-chat-todos-filter-menu
          className="absolute top-12 right-3 left-3 z-20 rounded-xl bg-popover p-1 shadow-[var(--sh-lg)] ring-1 ring-border/70"
        >
          <button
            type="button"
            role="menuitemradio"
            aria-checked={filter.kind === "all"}
            data-filter-option="all"
            onClick={() => {
              pendingTriggerFocusRef.current = true
              selectFilter({ kind: "all" })
              setMenuOpen(false)
            }}
            className={cn(
              "flex h-7 w-full items-center gap-2 rounded-md px-2 text-left type-callout transition-colors hover:bg-accent focus-visible:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
              filter.kind === "all" && "bg-accent/70 font-medium",
            )}
          >
            <span className="w-6 shrink-0" aria-hidden />
            <span className="min-w-0 flex-1 truncate">{t("pages:chatTodos.allProjects")}</span>
            <span className="ml-auto shrink-0 type-footnote tabular-nums text-tertiary">{snapshot.totalOpenCount}</span>
            <span className="flex w-4 shrink-0 justify-end" aria-hidden>
              {filter.kind === "all" && <CheckIcon className="size-3.5 text-foreground" />}
            </span>
          </button>

          {snapshot.projects.length > 0 && <div className="my-1 h-px bg-border/70" />}

          {snapshot.projects.map((p) => {
            const active = filter.kind === "project" && filter.projectId === p.id
            return (
              <button
                key={p.id}
                type="button"
                role="menuitemradio"
                aria-checked={active}
                data-filter-option={`project:${p.id}`}
                onClick={() => {
                  pendingTriggerFocusRef.current = true
                  selectFilter({ kind: "project", projectId: p.id })
                  setMenuOpen(false)
                }}
                className={cn(
                  "flex h-7 w-full items-center gap-2 rounded-md px-2 text-left type-callout transition-colors hover:bg-accent focus-visible:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
                  active && "bg-accent/70 font-medium",
                )}
              >
                <span className="flex w-6 shrink-0 items-center justify-center">
                  <ProjectTag tag={p.tag} />
                </span>
                <span className="min-w-0 flex-1 truncate">{p.name}</span>
                <span className="ml-auto shrink-0 type-footnote tabular-nums text-tertiary">{p.openCount}</span>
                <span className="flex w-4 shrink-0 justify-end" aria-hidden>
                  {active && <CheckIcon className="size-3.5 text-foreground" />}
                </span>
              </button>
            )
          })}

          <div className="my-1 h-px bg-border/70" />

          <button
            type="button"
            role="menuitemradio"
            aria-checked={filter.kind === "none"}
            data-filter-option="none"
            onClick={() => {
              pendingTriggerFocusRef.current = true
              selectFilter({ kind: "none" })
              setMenuOpen(false)
            }}
            className={cn(
              "flex w-full items-start gap-2 rounded-md px-2 py-1.5 text-left type-callout transition-colors hover:bg-accent focus-visible:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
              filter.kind === "none" && "bg-accent/70 font-medium",
            )}
          >
            <span className="flex w-6 shrink-0 justify-center pt-0.5" aria-hidden>
              <MessagesSquareIcon className="size-3.5 text-tertiary" strokeWidth={1.75} />
            </span>
            <span className="min-w-0 flex-1">
              <span className="block truncate">{t("pages:chatTodos.unattached")}</span>
              <span className="block type-footnote font-normal text-tertiary">
                {t("pages:chatTodos.unattachedSub")}
              </span>
            </span>
            <span className="ml-auto shrink-0 pt-0.5 type-footnote tabular-nums text-tertiary">
              {snapshot.unattachedOpenCount}
            </span>
            <span className="flex w-4 shrink-0 justify-end pt-0.5" aria-hidden>
              {filter.kind === "none" && <CheckIcon className="size-3.5 text-foreground" />}
            </span>
          </button>
        </div>
      )}

      {/* Optional inline QuickAdd when creating a personal todo directly from the left column */}
      {addingTodo && (
        <div
          className="mx-3 mb-2 shrink-0"
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation()
              setAddingTodo(false)
            }
          }}
          data-chat-todos-quickadd
        >
          <QuickAdd
            goals={(todos ?? []).filter((x) => x.assignee !== "steve")}
            autoFocus
            placeholder={t("pages:chatTodos.quickAddPlaceholder")}
          />
        </div>
      )}

      {/* Command search trigger button (uses data-chat-todos-search so sidebar's data-open-command stays unique) */}
      <button
        type="button"
        onClick={() => openSheet("command")}
        data-chat-todos-search
        className="mx-3 mb-1.5 flex h-8 shrink-0 items-center gap-2 rounded-lg bg-card px-2.5 text-left text-tertiary shadow-[var(--lift)] transition-[box-shadow,color] duration-120 hover:text-foreground hover:shadow-[var(--lift-hover)]"
      >
        <SearchIcon className="size-3.5 shrink-0" />
        <span className="min-w-0 flex-1 truncate type-callout">{t("pages:chatTodos.search")}</span>
        <Kbd className="ml-auto shrink-0">⌘K</Kbd>
      </button>

      {/* Scrollable attention column: Away line, Decide, Today · next (when folded), Mine, Running, Idle, Done today */}
      <div
        ref={scrollRef}
        data-more={scrollMore}
        data-chat-todos-scroll
        className="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2 data-[more~=end]:mask-b-from-[calc(100%-2rem)] data-[more~=start]:mask-t-from-[calc(100%-1rem)] [scrollbar-width:none]"
      >
        <AwayBanner
          awaySince={awaySince}
          dismissed={awayDismissed}
          onDismiss={() => {
            onFirstAction?.()
            onDismissAway?.()
          }}
        />

        <AttentionSectionsList
          snapshot={snapshot}
          filterKind={filter.kind}
          digestState={digestState}
          todayModel={todayModel}
          calendarConnected={calendarConnected}
          showTodayCompact={showTodayCompact}
          collapsedGroups={effectiveCollapsedGroups}
          expandedGroups={expandedGroups}
          expandedUrgent={expandedUrgent}
          activeSelected={activeSelected}
          now={now}
          tz={resolvedTz}
          formatTime={formatTime}
          onToggleCollapseGroup={(id) => toggleCollapseGroup(id, snapshot.runningHasException)}
          onToggleExpandGroup={toggleExpandGroup}
          onToggleUrgentFold={toggleUrgentFold}
          onSelectRow={handleSelectRow}
          onOpenToday={() => {
            onFirstAction?.()
            onOpenToday?.()
          }}
          onAddTodo={openQuickAdd}
          onFirstAction={onFirstAction}
        />

        {filter.kind !== "all" && hiddenTotal > 0 && (
          <div className="mx-2.5 mt-4 mb-3 type-footnote text-tertiary" data-chat-todos-hidden>
            {hiddenLine} ·{" "}
            <button
              type="button"
              onClick={() => {
                pendingTriggerFocusRef.current = true
                selectFilter({ kind: "all" })
              }}
              data-chat-todos-hidden-clear
              className="whitespace-nowrap text-muted-foreground underline decoration-border underline-offset-2 hover:text-foreground"
            >
              {t("pages:chatTodos.clearFilter")}
            </button>
          </div>
        )}
      </div>

      {/* Footer: 全部事项 ↗ */}
      <div
        className="flex h-10 shrink-0 items-center gap-1.5 border-t border-sidebar-border px-3.5 type-footnote text-muted-foreground"
        data-chat-todos-footer
      >
        <a
          href="#/items"
          data-chat-todos-all-items
          className="ml-auto flex shrink-0 items-center gap-0.5 rounded-md py-1 pl-1 text-muted-foreground transition-colors hover:text-foreground"
        >
          <span>{t("pages:chatTodos.allItems")}</span>
          <ArrowUpRightIcon className="size-3" />
        </a>
      </div>
    </aside>
  )
}

/** Narrow (<1024px / 390px) top-to-bottom attention stack placed above the conversation stream. */
export function MobileAttentionStack({
  selectedKey,
  onSelectRow,
  onSummary,
  tz,
  todos,
  todayModel,
  calendarConnected = true,
  digestState,
  awaySince,
  awayDismissed = false,
  onDismissAway,
  onOpenToday,
  onFirstAction,
}: ChatTodosPaneProps) {
  const t = useT()
  const now = useMinute()
  const userTz = useUserTimezone()?.effective || ""
  const resolvedTz = resolveTodayTz(tz || userTz)
  const formatTime = useRowTimeFormatter(resolvedTz)
  const workVer = useWorkSummary()

  const wsId = useShellSelector(() => st.workspace?.id ?? null)
  const ready = useShellSelector(() => st.ready)
  const projects = useShellSelector(() => st.projects)
  const bots = useShellSelector(() => st.bots)
  const items = getItems()
  const decisions = openDecisions()
  const sessions = sessionViews()

  const [addingTodo, setAddingTodo] = useState(false)
  const {
    expandedGroups,
    expandedUrgent,
    resolveCollapsedGroups,
    toggleCollapseGroup,
    toggleExpandGroup,
    toggleUrgentFold,
  } = useAttentionCollapseState()

  const built = useMemo(
    () =>
      buildChatTodoRows({
        decisions,
        items,
        sessions,
        todos: wsId ? (todos ?? null) : null,
        projects,
        bots,
        now,
        tz: resolvedTz,
        isItemRunning: itemRunning,
        labels: {
          formatDecisionQuestion: (d) => decisionText(d.question),
          cleanPermissionQuestion: permissionQuestion,
          draftReady: t("pages:chatTodos.draftReady"),
          sendFailed: t("thread:chanOut.failed"),
          sendUnknown: t("thread:chanOut.unknown"),
          stepText: (done, total) => t("pages:chatTodos.planStep", { done, total }),
          itemStateText: (kind) => t(`views:itemState.${kind}`),
          runningStateText: t("views:itemState.working"),
          idleNote: t("pages:chatTodos.idleNote"),
          orphanTitle: t("core:orphan.title"),
          noProject: t("common:state.none"),
        },
      }),
    [workVer, decisions, items, sessions, todos, wsId, projects, bots, now, resolvedTz, t],
  )

  const snapshot = useMemo(
    () => applyProjectFilterAndCap(built, { kind: "all" }, expandedGroups, GROUP_VISIBLE_LIMIT),
    [built, expandedGroups],
  )
  const effectiveCollapsedGroups = resolveCollapsedGroups(snapshot.runningHasException)

  const summary = useMemo<ChatTodosSummary>(
    () => ({
      todoIds: (wsId ? todos ?? [] : []).map((x) => x.id),
      todosReady: !wsId || todos !== null,
      counts: {
        decide: built.decide.length,
        mine: built.todo.length,
        running: built.running.length,
        idle: built.idle.length,
        done_today: built.doneToday.length,
      },
    }),
    [wsId, todos, built],
  )
  useEffect(() => {
    if (!ready) return
    onSummary?.(summary)
  }, [ready, onSummary, summary])

  if (!wsId) {
    return null
  }

  return (
    <div
      data-mobile-attention-stack
      className="lg:hidden relative z-10 shrink-0 max-h-[42dvh] overflow-y-auto border-b border-sidebar-border bg-sidebar px-1.5 py-1.5 [scrollbar-width:none]"
    >
      <AwayBanner
        awaySince={awaySince}
        dismissed={awayDismissed}
        onDismiss={() => {
          onFirstAction?.()
          onDismissAway?.()
        }}
      />

      {addingTodo && (
        <div
          className="mx-1.5 mb-2"
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation()
              setAddingTodo(false)
            }
          }}
          data-chat-todos-quickadd
        >
          <QuickAdd
            goals={(todos ?? []).filter((x) => x.assignee !== "steve")}
            autoFocus
            placeholder={t("pages:chatTodos.quickAddPlaceholder")}
          />
        </div>
      )}

      <AttentionSectionsList
        snapshot={snapshot}
        filterKind="all"
        digestState={digestState}
        todayModel={todayModel}
        calendarConnected={calendarConnected}
        showTodayCompact={Boolean(todayModel)}
        collapsedGroups={effectiveCollapsedGroups}
        expandedGroups={expandedGroups}
        expandedUrgent={expandedUrgent}
        activeSelected={selectedKey ?? null}
        now={now}
        tz={resolvedTz}
        formatTime={formatTime}
        onToggleCollapseGroup={(id) => toggleCollapseGroup(id, snapshot.runningHasException)}
        onToggleExpandGroup={toggleExpandGroup}
        onToggleUrgentFold={toggleUrgentFold}
        onSelectRow={(row) => {
          onFirstAction?.()
          onSelectRow?.(row)
        }}
        onOpenToday={() => {
          onFirstAction?.()
          onOpenToday?.()
        }}
        onAddTodo={() => setAddingTodo(true)}
        onFirstAction={onFirstAction}
      />
    </div>
  )
}
