/* Chat page left-hand global todos column (UX v2 Phase 1 C1): groups decisions, personal todos, running work,
 * and today's completed items across projects and channels with stateful project filtering and per-group collapse. */
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react"
import { cn } from "cn"
import {
  ArrowUpRightIcon,
  CalendarIcon,
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CircleCheckIcon,
  CircleIcon,
  ClockIcon,
  FileTextIcon,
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
import {
  ANALYSIS_REPORT_UNREADABLE_KEY,
  analysisReportLabelKey,
  analysisReportShortKey,
  analysisReportTone,
  type AnalysisReportTone,
} from "@/analysis-report"
import { hmIn, resolveTodayTz } from "@/calendar/model"
import { HarnessMark } from "@/components/harness-mark"
import { inferredTodoBadgeLabel } from "@/digest/digest-rollup-card"
import { Button } from "@/components/ui/button"
import { Kbd } from "@/components/ui/kbd"
import { openDecisions, sessionViews } from "@/data/sync"
import { useT } from "@/i18n"
import { decisionText } from "@/i18n/decision"
import { monthDayShort, span } from "@/i18n/format"
import { permissionQuestion } from "@/permission-question"
import { useWorkSummary } from "@/running-pill"
import { getItems, itemRunning, st, useShellSelector, useUserTimezone } from "@/store"
import { loadTodos, useMinute, useTodos } from "@/todos/data"
import { dueWhen, type Todo } from "@/todos/model"
import { QuickAdd, complete, drop, useDueText } from "@/todos/parts"
import { openSheet, useScrollMore } from "@/ui"
import {
  applyProjectFilterAndCap,
  buildChatTodoRows,
  GROUP_VISIBLE_LIMIT,
  isProjectFilterExpired,
  readStoredProjectFilterEntry,
  reconcileProjectFilter,
  writeStoredProjectFilter,
  type ChatTodoGroupId,
  type ChatTodoRow,
  type ChatTodoSourceKind,
  type ChatTodoTime,
  type ProjectFilter,
} from "./chat-todos-model"

const SOURCE_ICON: Record<ChatTodoSourceKind, typeof MailIcon> = {
  calendar: CalendarIcon,
  mail: MailIcon,
  chat: MessagesSquareIcon,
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
    row.group === "todo" && row.todo && row.todo.source !== "you"
      ? inferredTodoBadgeLabel(t, row.todo.inferred_kind, row.todo.source)
      : null
  const rawLabel = row.sourceLabel || t(`pages:chatTodos.source.${row.sourceKind}`)
  const label = inferred ? `${inferred} · ${rawLabel}` : rawLabel
  return (
    <span className="inline-flex min-w-0 shrink-0 items-center gap-1" data-chat-todo-source={row.sourceKind}>
      <Icon className="size-3 shrink-0 text-tertiary" strokeWidth={1.75} aria-hidden />
      <span className="max-w-[9rem] truncate">{label}</span>
    </span>
  )
}

/** Mounted only when a workspace is active so standalone test fixtures without a workspace make no network calls. */
function WorkspaceTodosReader({ onTodos }: { onTodos: (todos: Todo[] | null) => void }) {
  const shared = useTodos()
  useEffect(() => {
    onTodos(shared.todos)
  }, [shared.todos, shared.ver, onTodos])
  return null
}

const REPORT_TONE_CLASS: Record<AnalysisReportTone, string> = {
  done: "text-success",
  fail: "text-destructive",
  wait: "text-attention",
  run: "text-blue",
  neutral: "text-muted-foreground",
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
}

export function ChatTodosPane({
  selectedKey: controlledSelected,
  onSelectRow,
  onSummary,
  tz,
}: {
  selectedKey?: string | null
  onSelectRow?: (row: ChatTodoRow) => void
  onSummary?: (summary: ChatTodosSummary) => void
  tz?: string
} = {}) {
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

  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const todos = wsId ? wsTodos : null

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
  const [doneOpen, setDoneOpen] = useState(false)
  const [reportsOpen, setReportsOpen] = useState(false)
  const [internalSelected, setInternalSelected] = useState<string | null>(null)
  const [collapsedGroups, setCollapsedGroups] = useState<ReadonlySet<ChatTodoGroupId>>(() => new Set())
  const [expandedGroups, setExpandedGroups] = useState<ReadonlySet<ChatTodoGroupId>>(() => new Set())
  const [expandedUrgent, setExpandedUrgent] = useState<ReadonlySet<ChatTodoGroupId>>(() => new Set())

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

  useEffect(() => {
    if (!doneOpen) setReportsOpen(false)
  }, [doneOpen, wsId])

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

  const selectedProject =
    filter.kind === "project"
      ? snapshot.projects.find((p) => p.id === filter.projectId) ?? null
      : null

  useEffect(() => {
    if (!onSummary) return
    onSummary({
      todoIds: (todos ?? []).map((td) => td.id),
      todosReady: !wsId || wsTodos !== null,
    })
  }, [onSummary, todos, wsId, wsTodos])

  const toggleCollapseGroup = (id: ChatTodoGroupId) => {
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

  const moveMenuFocus = (delta: number) => {
    const items = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
    if (!items?.length) return
    const arr = Array.from(items)
    const idx = arr.findIndex((el) => el === document.activeElement)
    const nextIdx = idx === -1 ? (delta > 0 ? 0 : arr.length - 1) : (idx + delta + arr.length) % arr.length
    arr[nextIdx]?.focus()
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

  const hasVisibleOpen = snapshot.groups.some((g) => g.visibleRows.length > 0 || g.foldedUrgent.length > 0)

  const renderRow = (row: ChatTodoRow, variant: "default" | "folded" | "done" = "default") => {
    const selected = activeSelected === row.key
    const isDoneReport = variant === "done" && Boolean(row.isAnalysisReport)
    const report = isDoneReport ? row.analysisReport : undefined
    const isUnreadableReport = isDoneReport && !report
    const reportTone = report ? analysisReportTone(report.state) : "neutral"
    const timeText = formatTime(row.time, now)
    const reportLabel = report
      ? t(analysisReportShortKey(report.state))
      : t(ANALYSIS_REPORT_UNREADABLE_KEY)
    const rowLabel = [row.title, isDoneReport ? reportLabel : (row.projectName ?? row.sourceLabel), timeText]
      .filter(Boolean)
      .join(" · ")
    return (
      <div
        key={row.key}
        className={cn(
          "group/row relative grid grid-cols-[16px_minmax(0,1fr)_auto] items-center gap-x-2 rounded-lg px-2 py-[5px] transition-colors hover:bg-sidebar-accent/70",
          selected && "bg-sidebar-accent",
        )}
        data-chat-todo-row={row.key}
        data-chat-todo-group={row.group}
        data-chat-todo-project-id={row.projectId ?? ""}
        data-chat-todo-folded={variant === "folded" ? "true" : undefined}
        data-analysis-report-state={variant === "done" ? (report?.state ?? (isUnreadableReport ? "unreadable" : undefined)) : undefined}
        data-selected={selected ? "true" : undefined}
      >
        {variant === "done" ? (
          <span className="flex h-5 items-center justify-center" aria-hidden>
            {isUnreadableReport || (report && report.state !== "done") ? (
              <FileTextIcon className={cn("size-3.5", REPORT_TONE_CLASS[reportTone])} strokeWidth={2} />
            ) : (
              <CircleCheckIcon className="size-3.5 text-success" strokeWidth={2} />
            )}
          </span>
        ) : row.group === "todo" && row.todo ? (
          <button
            type="button"
            onClick={() => void complete(row.todo!, true)}
            aria-label={t("pages:chatTodos.markDone")}
            data-chat-todo-complete={row.entityId}
            className="relative z-10 -ml-0.5 flex size-5 items-center justify-center rounded text-tertiary transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <CircleIcon className="size-3.5" strokeWidth={1.75} />
          </button>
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
            setInternalSelected(row.key)
            if (onSelectRow) {
              e.preventDefault()
              onSelectRow(row)
            }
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
            "pl-1 type-footnote tabular-nums",
            row.dueUrgent ? "font-medium text-attention" : "text-tertiary",
          )}
          data-chat-todo-time
        >
          {timeText}
        </span>

        <span aria-hidden />
        <span className="flex min-w-0 items-center gap-1 type-footnote text-muted-foreground">
          {isDoneReport ? (
            report ? (
              <span
                className={cn("min-w-0 truncate", REPORT_TONE_CLASS[reportTone])}
                title={t(analysisReportLabelKey(report))}
                data-chat-todo-report-status={report.state}
              >
                {t(analysisReportShortKey(report.state))}
              </span>
            ) : (
              <span
                className="inline-flex min-w-0 items-center truncate rounded bg-muted/80 px-1.5 py-px type-label text-muted-foreground"
                title={t(ANALYSIS_REPORT_UNREADABLE_KEY)}
                data-chat-todo-report-status="unreadable"
              >
                {t(ANALYSIS_REPORT_UNREADABLE_KEY)}
              </span>
            )
          ) : (
            <>
              <SourceBadge row={row} />
              {row.note && (
                <>
                  <span className="shrink-0 text-tertiary/70">·</span>
                  <span className="min-w-0 truncate">{row.note}</span>
                </>
              )}
            </>
          )}
        </span>
        <span className="flex items-center justify-end gap-1 pl-1">
          {row.group === "todo" && row.todo?.state === "open" && row.todo.source === "steve" && (
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation()
                void drop(row.todo!)
              }}
              aria-label={t("todos:action.removeInferred")}
              title={t("todos:action.removeInferred")}
              data-todo-remove={row.entityId}
              className="relative z-10 flex size-5 items-center justify-center rounded text-muted-foreground transition-colors hover:text-destructive focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <XIcon className="size-3.5" />
            </button>
          )}
          {row.harness && <HarnessMark harness={row.harness} className="size-3.5" aria-hidden />}
        </span>
      </div>
    )
  }

  return (
    <aside
      aria-label={t("pages:chatTodos.title")}
      className="relative hidden h-full min-h-0 w-[280px] shrink-0 flex-col border-r border-sidebar-border bg-sidebar lg:flex xl:w-[300px]"
      data-chat-todos
    >
      {wsId && <WorkspaceTodosReader onTodos={setWsTodos} />}

      {/* Header: title + single "All projects" filter + New todo button */}
      <div className="flex h-13 shrink-0 items-center gap-1 px-3.5" data-chat-todos-header>
        <span className="shrink-0 type-headline">{t("pages:chatTodos.title")}</span>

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
              "ml-1 flex h-6 min-w-0 items-center gap-1 rounded-md px-1.5 type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
              menuOpen && "bg-sidebar-accent text-foreground",
            )}
          >
            <span className="truncate">{t("pages:chatTodos.allProjects")}</span>
            <ChevronDownIcon className="size-3 shrink-0" />
          </button>
        ) : (
          <div
            className="ml-1 flex h-6 min-w-0 max-w-[146px] items-center rounded-md bg-sidebar-accent pr-0.5 pl-1.5"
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

      {/* Filter dropdown bounded strictly within the left column (G14) */}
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
              const items = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
              items?.[0]?.focus()
            } else if (e.key === "End") {
              e.preventDefault()
              const items = menuRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]')
              if (items?.length) items[items.length - 1]?.focus()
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
            goals={todos ?? []}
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
        className="mx-3 mb-1 flex h-8 shrink-0 items-center gap-2 rounded-lg bg-card px-2.5 text-left text-tertiary shadow-[var(--lift)] transition-[box-shadow,color] duration-120 hover:text-foreground hover:shadow-[var(--lift-hover)]"
      >
        <SearchIcon className="size-3.5 shrink-0" />
        <span className="min-w-0 flex-1 truncate type-callout">{t("pages:chatTodos.search")}</span>
        <Kbd className="ml-auto shrink-0">⌘K</Kbd>
      </button>

      {/* Scrollable status-grouped list with top/bottom scroll masks (G13) */}
      <div
        ref={scrollRef}
        data-more={scrollMore}
        data-chat-todos-scroll
        className="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2 data-[more~=end]:mask-b-from-[calc(100%-2rem)] data-[more~=start]:mask-t-from-[calc(100%-1rem)] [scrollbar-width:none]"
      >
        {!hasVisibleOpen && (
          <div className="px-3 py-8 text-center type-footnote text-tertiary" data-chat-todos-empty>
            {filter.kind === "all" ? t("pages:chatTodos.empty") : t("pages:chatTodos.emptyFiltered")}
          </div>
        )}

        {snapshot.groups.map((g) => {
          if (!g.visibleRows.length && !g.foldedUrgent.length) return null
          const collapsed = collapsedGroups.has(g.id)
          const urgentExpanded = expandedUrgent.has(g.id)
          const groupExpanded = expandedGroups.has(g.id)
          const hasOverflowToggle = g.overflowCount > 0 || (groupExpanded && g.totalMatching > GROUP_VISIBLE_LIMIT)
          const foldNames = g.foldedUrgent
            .map((r) => (g.id === "decide" && r.urgentDetail ? `${r.title} · ${r.urgentDetail}` : r.title))
            .join(t("pages:listSep"))
          const foldText =
            g.id === "decide"
              ? t("pages:chatTodos.urgentDecide", { count: g.foldedUrgent.length, names: foldNames })
              : t("pages:chatTodos.urgentTodo", { count: g.foldedUrgent.length, names: foldNames })

          return (
            <section key={g.id} className="mt-3" data-chat-todos-group={g.id}>
              <button
                type="button"
                onClick={() => toggleCollapseGroup(g.id)}
                aria-expanded={!collapsed}
                data-chat-todos-group-toggle={g.id}
                className="flex w-full items-center gap-1.5 rounded-md px-2.5 pb-1 text-left type-label text-muted-foreground transition-colors hover:text-foreground"
              >
                <ChevronDownIcon
                  className={cn("size-3 shrink-0 text-tertiary transition-transform duration-150", collapsed && "-rotate-90")}
                />
                <span>{t(`pages:chatTodos.group.${g.id}`)}</span>
                <span className="font-normal tabular-nums text-tertiary" data-chat-todos-group-count={g.id}>
                  {g.totalMatching > 0 && g.totalMatching}
                  {g.foldedUrgent.length > 0 && (
                    <>
                      {g.totalMatching > 0 && " "}· {t("pages:chatTodos.groupCountOther", { count: g.foldedUrgent.length })}
                    </>
                  )}
                </span>
              </button>

              {!collapsed && (
                <div>
                  {g.foldedUrgent.length > 0 && (
                    <button
                      type="button"
                      onClick={() => toggleUrgentFold(g.id)}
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
                      {g.foldedUrgent.map((row) => renderRow(row, "folded"))}
                    </div>
                  )}

                  {g.visibleRows.map((row) => renderRow(row))}

                  {hasOverflowToggle && (
                    <button
                      type="button"
                      onClick={() => toggleExpandGroup(g.id)}
                      aria-expanded={groupExpanded}
                      data-chat-todos-overflow={g.id}
                      className="mt-0.5 flex w-full items-center gap-2 rounded-lg px-2 py-[5px] text-left type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground"
                    >
                      <span className="flex w-4 shrink-0 justify-center" aria-hidden>
                        <ClockIcon className="size-3 opacity-0" />
                      </span>
                      <span className="min-w-0 truncate">
                        {groupExpanded
                          ? t("pages:chatTodos.overflowLess")
                          : t("pages:chatTodos.overflowMore", { count: g.overflowCount })}
                      </span>
                    </button>
                  )}
                </div>
              )}
            </section>
          )
        })}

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

      {/* Expandable Today's Done drawer (shows completed work, with analysis reports folded at the end) */}
      {doneOpen && (
        <div
          className="max-h-72 shrink-0 overflow-y-auto border-t border-sidebar-border/70 px-1.5 py-2"
          data-chat-todos-done-list
        >
          {snapshot.doneToday.length ? (
            snapshot.doneToday.map((row) => renderRow(row, "done"))
          ) : (
            <div className="px-2.5 py-2 type-footnote text-tertiary">{t("pages:chatTodos.doneEmpty")}</div>
          )}

          {snapshot.reportsToday.length > 0 && (
            <div className="mt-1 border-t border-sidebar-border/60 pt-1">
              <button
                type="button"
                onClick={() => setReportsOpen((o) => !o)}
                aria-expanded={reportsOpen}
                data-chat-todos-reports-toggle
                data-chat-todos-report-count={snapshot.reportsTodayCount}
                className="flex w-full items-center gap-1.5 rounded-md px-2 py-1.5 text-left type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent/70 hover:text-foreground"
              >
                <FileTextIcon className="size-3.5 shrink-0 text-tertiary" strokeWidth={1.75} aria-hidden />
                <span className="min-w-0 flex-1 truncate">
                  {t("pages:chatTodos.autoReports", { count: snapshot.reportsTodayCount })}
                </span>
                <ChevronRightIcon
                  className={cn("size-3 shrink-0 text-tertiary transition-transform duration-150", reportsOpen && "rotate-90")}
                />
              </button>
              {reportsOpen && (
                <div className="mt-0.5 flex flex-col" data-chat-todos-reports-list>
                  {snapshot.reportsToday.map((row) => renderRow(row, "done"))}
                </div>
              )}
            </div>
          )}
        </div>
      )}

      {/* Footer: 今天完成 N ›  /  全部事项 ↗ */}
      <div className="flex h-10 shrink-0 items-center gap-1.5 border-t border-sidebar-border px-3.5 type-footnote text-muted-foreground" data-chat-todos-footer>
        <button
          type="button"
          onClick={() => setDoneOpen((o) => !o)}
          aria-expanded={doneOpen}
          data-chat-todos-done-toggle
          className="flex min-w-0 items-center gap-1.5 rounded-md py-1 pr-1 text-left transition-colors hover:text-foreground"
        >
          <CircleCheckIcon className="size-3.5 shrink-0 text-success" strokeWidth={2} aria-hidden />
          <span className="shrink-0 whitespace-nowrap">{t("pages:chatTodos.group.done")}</span>
          <span className="shrink-0 tabular-nums text-tertiary" data-chat-todos-done-count>
            {snapshot.doneTodayCount}
          </span>
          <ChevronRightIcon
            className={cn("size-3 shrink-0 text-tertiary transition-transform duration-150", doneOpen && "-rotate-90")}
          />
        </button>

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
