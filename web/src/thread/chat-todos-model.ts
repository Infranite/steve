/* Pure data model for the Chat view's left-hand global todos pane (UX v2 Phase 1 C1).
 * Kept free of React, DOM, and i18n runtime imports so Node unit tests exercise the exact production logic. */
import { resolveTodayTz, todayKeyIn } from "../calendar/model.ts"
import { laneOf } from "../item-lanes.ts"
import { itemState, type StateKind } from "../item-state.ts"
import { inboxDecisionHref } from "../inbox-link.ts"
import {
  DECIDE_VISIBLE_MAX,
  DEFAULT_COLLAPSED_SLOT_KEYS,
  DONE_VISIBLE_MAX,
  MY_TODO_VISIBLE_MAX,
  STEP_PREVIEW_PER_GOAL,
  STEVE_GOALS_VISIBLE_MAX,
  goalExceptionRank,
  isGoalException,
  isMemDecision,
  isStandaloneSessionActive,
  placement,
} from "./attention-placement.ts"
import { byUrgency, isClosedBySource, isInferredTodo, safeTodoLink, type Todo } from "../todos/model.ts"
import type { DecisionView } from "../gen/DecisionView.ts"
import type { GoalStepPreview } from "../gen/GoalStepPreview.ts"
import type { GoalSummary } from "../gen/GoalSummary.ts"
import type { ItemSourceKind } from "../gen/ItemSourceKind.ts"
import type { SessionView } from "../gen/SessionView.ts"
import type { StepState } from "../gen/StepState.ts"

export const GROUP_VISIBLE_LIMIT = MY_TODO_VISIBLE_MAX
export const FILTER_TTL_MS = 4 * 60 * 60 * 1000
export const FILTER_STORAGE_PREFIX = "steve-chat-todo-filter:"
export const ONE_MINUTE_MS = 60_000
export const ONE_HOUR_MS = 60 * 60_000

/** Option id identifying uncertain-outcome `chan_message` fail decisions (`outbound.rs::UNKNOWN_OPTIONS`). */
const CHAN_UNKNOWN_SEND_OPTION = "sent"
/** Option id identifying uncertain-outcome `mail_draft` fail decisions (`steve-mail/src/send.rs::UNKNOWN_OPTIONS`). */
const MAIL_UNKNOWN_SEND_OPTION = "confirmed_not_sent"

export type ChatTodoGroupId = "decide" | "todo" | "running" | "idle" | "done"
export const DEFAULT_COLLAPSED_GROUPS: ReadonlySet<ChatTodoGroupId> = new Set<ChatTodoGroupId>(
  DEFAULT_COLLAPSED_SLOT_KEYS,
)
export type ChatTodoSourceKind = "chat" | "mail" | "calendar" | "github" | "doc" | "session" | "personal" | "signal" | "integration"
export type ProjectFilter =
  | { kind: "all" }
  | { kind: "none" }
  | { kind: "project"; projectId: string }

export type ChatTodoTime =
  | { kind: "none" }
  | { kind: "minutes"; count: number }
  | { kind: "hm"; at: number }
  | { kind: "date"; at: number }
  | { kind: "due"; due: number | null; dueDate: string | null }
  | { kind: "span"; ms: number }

export type ChatTodoItemInput = {
  id: string
  t: string
  b: string
  st: string
  phase?: "ready" | "active" | "paused" | "closing" | "closed"
  source: ItemSourceKind
  src?: readonly [string, ItemSourceKind]
  project: string | null
  progress: string
  planDone?: number
  planTotal?: number
  arch?: boolean
  snoozeUntil?: number
  parent?: { item?: string | null; s?: string | null; at?: number } | null
  waits?: { q: string }[]
  awaitingDecision?: boolean
  hasQueued?: boolean
  dispatching?: boolean
  waitingSubtasks?: boolean
  created: number
  updated: number
  ss?: readonly string[]
}

export type ChatTodoProjectInput = {
  id: string
  name: string
  path: string
  archived: boolean
}

export type ChatTodoBotInput = {
  id: string
  main?: boolean
  harness?: string
}

export type SteveGoalRowData = {
  goalId: string
  summary: GoalSummary
  hasException: boolean
  exceptionRank: number
  needsYouCount: number
  stuckCount: number
  cancelledCount: number
  previewStep: GoalStepPreview | null
  childSteps: GoalStepPreview[]
}

export type ChatTodoRow = {
  key: string
  group: ChatTodoGroupId
  entityKind: "decision" | "todo" | "item" | "session"
  entityId: string
  itemId?: string | null
  sessionId?: string | null
  title: string
  note: string
  projectId: string | null
  projectName: string | null
  projectTag: string | null
  sourceKind: ChatTodoSourceKind
  sourceLabel?: string
  sourceHref?: string | null
  sourceAccount?: { id: string; label: string; adapter: string } | null
  isInferred?: boolean
  goalProgress?: { done: number; total: number } | null
  steveGoal?: SteveGoalRowData
  doneBy?: "you" | "item" | "source"
  doneLabel?: string
  href: string
  harness: string | null
  time: ChatTodoTime
  dueUrgent: boolean
  urgent: boolean
  urgentDetail?: string
  todo?: Todo
  sortAt: number
  priorityRank: number
}

export type ProjectOption = {
  id: string
  name: string
  tag: string
  openCount: number
}

export type BuiltChatTodos = {
  decide: ChatTodoRow[]
  todo: ChatTodoRow[]
  running: ChatTodoRow[]
  idle: ChatTodoRow[]
  doneToday: ChatTodoRow[]
  runningHasException: boolean
  projects: ProjectOption[]
  unattachedOpenCount: number
  totalOpenCount: number
}

export type FilteredGroup = {
  id: Exclude<ChatTodoGroupId, "done">
  visibleRows: ChatTodoRow[]
  totalMatching: number
  overflowCount: number
  foldedUrgent: ChatTodoRow[]
}

export type ChatTodosSnapshot = {
  groups: FilteredGroup[]
  doneToday: ChatTodoRow[]
  visibleDoneToday: ChatTodoRow[]
  doneOverflowCount: number
  doneTodayCount: number
  runningHasException: boolean
  projects: ProjectOption[]
  unattachedOpenCount: number
  totalOpenCount: number
  totalDecideCount: number
  hiddenOtherProjects: number
  hiddenUnattached: number
}

export type BuildChatTodosLabels = {
  formatDecisionQuestion?: (d: DecisionView) => string
  cleanPermissionQuestion?: (text: string) => string
  draftReady?: string
  sendFailed?: string
  sendUnknown?: string
  stepText?: (done: number, total: number) => string
  itemStateText?: (kind: StateKind) => string
  runningStateText?: string
  idleNote?: string
  orphanTitle?: string
  noProject?: string
}

export type BuildChatTodosInput = {
  decisions: readonly DecisionView[]
  items: readonly ChatTodoItemInput[]
  sessions: readonly SessionView[]
  todos: readonly Todo[] | null | undefined
  projects: readonly ChatTodoProjectInput[]
  bots: Readonly<Record<string, ChatTodoBotInput>>
  now: number
  tz?: string | null
  isItemRunning?: (itemId: string) => boolean
  labels?: BuildChatTodosLabels
}

export type StorageLike = {
  getItem: (key: string) => string | null
  setItem: (key: string, value: string) => void
  removeItem: (key: string) => void
}

const ASCII_LEAD_RE = /^[A-Za-z0-9]/
const MULTI_WORD_SPLIT_RE = /[\s._/-]+/

/** Deterministic two-letter gray project badge (e.g. `billing-api` -> `BA`, `webSite` -> `WS`). */
export function projectTag(name: string): string {
  const trimmed = name.trim()
  if (!trimmed) return "PR"
  if (!ASCII_LEAD_RE.test(trimmed)) {
    const [first] = Array.from(trimmed)
    return first ?? "PR"
  }
  const parts = trimmed
    .split(MULTI_WORD_SPLIT_RE)
    .map((p) => p.replace(/[^A-Za-z0-9]/g, ""))
    .filter(Boolean)
  if (parts.length >= 2) {
    return (parts[0][0] + parts[1][0]).toUpperCase()
  }
  const word = parts[0] ?? trimmed.replace(/[^A-Za-z0-9]/g, "")
  if (!word) return "PR"
  const camelSecond = word.slice(1).match(/[A-Z]/)?.[0]
  if (camelSecond) return (word[0] + camelSecond).toUpperCase()
  return word.slice(0, 2).toUpperCase()
}

export function normalizePath(path: string): string {
  const trimmed = path.trim()
  if (trimmed === "/") return "/"
  return trimmed.replace(/\/+$/, "")
}

export function matchSessionProject(
  cwd: string,
  projects: readonly ChatTodoProjectInput[],
): string | null {
  const norm = normalizePath(cwd)
  if (!norm) return null
  for (const p of projects) {
    if (!p.path) continue
    if (normalizePath(p.path) === norm) return p.id
  }
  return null
}

export function sourceKindForTodo(todo: Todo): { kind: ChatTodoSourceKind; label?: string } {
  const first = todo.sources?.[0]
  const conv = first?.conv ?? ""
  const href = first?.href ?? ""
  const linkLabel = todo.source_link_label?.trim() || undefined
  if (todo.origin.kind === "inferred" && todo.origin.source.kind === "github_repo") {
    return { kind: "github", label: linkLabel ?? todo.origin.source.repo_full_name }
  }
  if (
    todo.block_event ||
    conv.startsWith("calendar:") ||
    conv.startsWith("cal:") ||
    href.startsWith("#/calendar")
  ) {
    return { kind: "calendar", label: linkLabel ?? first?.name ?? undefined }
  }
  if (
    (todo.origin.kind === "inferred" && todo.origin.source.kind === "mail_folder") ||
    conv.startsWith("mail_thread:") ||
    conv.startsWith("mail:") ||
    href.startsWith("#/mail")
  ) {
    return { kind: "mail", label: linkLabel ?? first?.name ?? undefined }
  }
  if (
    (todo.origin.kind === "inferred" && todo.origin.source.kind === "channel_space") ||
    conv.startsWith("space:") ||
    href.startsWith("#/channels") ||
    href.startsWith("#/c/")
  ) {
    return { kind: "chat", label: linkLabel ?? first?.name ?? undefined }
  }
  if (linkLabel) return { kind: "integration", label: linkLabel }
  if (first?.name) return { kind: "doc", label: first.name }
  if (todo.matter?.title) return { kind: "doc", label: todo.matter.title }
  return { kind: "personal" }
}

const ITEM_SOURCE_BUCKET: Record<ItemSourceKind, ChatTodoSourceKind> = {
  chat: "chat",
  chat_proposal: "chat",
  chan: "chat",
  mail: "mail",
  sched: "calendar",
  digest_parent: "calendar",
  digest_batch: "calendar",
  manual: "personal",
  fork: "session",
  script: "session",
  workflow: "session",
  sig: "signal",
  mcp: "integration",
  a2a: "integration",
}

/**
 * Groups canonical Hub `ItemSourceKind` codes into compact sidebar icon/label buckets (pure
 * presentation). Unknown values are never defaulted to `"chat"`.
 */
export function sourceKindForItem(source: ItemSourceKind): ChatTodoSourceKind {
  switch (source) {
    case "chat":
    case "chat_proposal":
    case "chan":
    case "mail":
    case "sched":
    case "digest_parent":
    case "digest_batch":
    case "manual":
    case "fork":
    case "script":
    case "workflow":
    case "sig":
    case "mcp":
    case "a2a":
      return ITEM_SOURCE_BUCKET[source]
    default: {
      const exhaustive: never = source
      throw new Error(`Unknown item source kind: ${String(exhaustive)}`)
    }
  }
}

export function sourceKindForDecision(
  subjectType: string,
  spaceId: string | null,
  itemSource?: ItemSourceKind,
): ChatTodoSourceKind {
  if (subjectType === "mail_draft") return "mail"
  if (subjectType === "chan_message" || spaceId) return "chat"
  if (itemSource) return sourceKindForItem(itemSource)
  if (subjectType === "tool_call") return "session"
  return "chat"
}

export function decisionTime(created: number, now: number, tz?: string | null): ChatTodoTime {
  if (!created) return { kind: "none" }
  const resolvedTz = resolveTodayTz(tz)
  if (todayKeyIn(created, resolvedTz) !== todayKeyIn(now, resolvedTz)) return { kind: "date", at: created }
  const ageMs = Math.max(0, now - created)
  if (ageMs < ONE_HOUR_MS) {
    return { kind: "minutes", count: Math.max(1, Math.floor(ageMs / ONE_MINUTE_MS)) }
  }
  return { kind: "hm", at: created }
}

export function runningTime(startedAt: number, now: number): ChatTodoTime {
  if (!startedAt) return { kind: "none" }
  return { kind: "span", ms: Math.max(ONE_MINUTE_MS, now - startedAt) }
}

function visibleHarness(
  harness: string | undefined | null,
  botId: string | undefined | null,
  bots: Readonly<Record<string, ChatTodoBotInput>>,
): string | null {
  if (harness && harness.trim()) return harness
  if (!botId) return null
  const bot = bots[botId]
  if (!bot || bot.main) return null
  return bot.harness?.trim() || null
}

export { isMemDecision, isStandaloneSessionActive }

function defaultDecisionQuestion(d: DecisionView): string {
  return d.question.kind === "raw" ? d.question.text : d.question.template.code
}

function isDecideEscalated(d: DecisionView): boolean {
  if (d.subject_type !== "chan_message" || d.kind !== "approve") return false
  const res = d.result
  return typeof res === "object" && res !== null && (res as Record<string, unknown>).escalated === true
}

function indexSessionsByItem(sessions: readonly SessionView[]): {
  bestActiveByItem: Map<string, SessionView>
  runningItemIds: Set<string>
} {
  const bestActiveByItem = new Map<string, SessionView>()
  const runningItemIds = new Set<string>()
  const isLive = (s: SessionView) => s.status === "running" || s.status === "starting"
  for (const s of sessions) {
    if (!s.item_id) continue
    if (isLive(s)) {
      runningItemIds.add(s.item_id)
    }
    if (s.status === "ended") continue
    const prev = bestActiveByItem.get(s.item_id)
    const sLive = isLive(s)
    const prevLive = prev ? isLive(prev) : false
    if (
      !prev
      || (sLive && !prevLive)
      || (sLive === prevLive && (s.no > prev.no || (s.no === prev.no && s.created > prev.created)))
    ) {
      bestActiveByItem.set(s.item_id, s)
    }
  }
  return { bestActiveByItem, runningItemIds }
}

function isFoldedDigestItem(
  item: Pick<ChatTodoItemInput, "id" | "source" | "src" | "parent">,
  byId: ReadonlyMap<string, Pick<ChatTodoItemInput, "id" | "source" | "src">>,
): boolean {
  if (item.source === "digest_batch" || item.src?.[1] === "digest_batch") return true
  const pid = item.parent?.item
  if (!pid || pid === item.id) return false
  const parent = byId.get(pid)
  return parent?.source === "digest_parent" || parent?.src?.[1] === "digest_parent"
}

/** Shared active-work counter powering the sidebar 事项 badge so it always equals running + idle in C1. */
export function countActiveItemWork(params: {
  items: readonly ChatTodoItemInput[]
  sessions: readonly SessionView[]
  decisions: readonly DecisionView[]
  now?: number
  isItemRunning?: (itemId: string) => boolean
}): { running: number; waiting: number } {
  const { items, sessions, decisions, now = Date.now(), isItemRunning } = params
  const itemById = new Map<string, ChatTodoItemInput>()
  for (const it of items) itemById.set(it.id, it)

  const decideItemIds = new Set<string>()
  const decideSessionIds = new Set<string>()
  for (const d of decisions) {
    if (d.status !== "open" || d.tier !== "decide" || isMemDecision(d)) continue
    const linked = d.item_id ? itemById.get(d.item_id) : undefined
    if (linked?.arch || (linked?.snoozeUntil ?? 0) > now) continue
    if (linked) decideItemIds.add(linked.id)
    if (d.session_id) decideSessionIds.add(d.session_id)
  }

  const { runningItemIds } = indexSessionsByItem(sessions)
  let running = 0
  let waiting = 0

  for (const item of items) {
    if (item.arch || (item.snoozeUntil ?? 0) > now) continue
    if (isFoldedDigestItem(item, itemById)) continue
    if (decideItemIds.has(item.id)) {
      waiting++
      continue
    }
    const live = isItemRunning ? isItemRunning(item.id) : runningItemIds.has(item.id)
    const lane = laneOf(itemState(item, live))
    if (lane === "running") running++
    else if (lane === "needs") waiting++
  }

  for (const s of sessions) {
    if (decideSessionIds.has(s.id)) continue
    if (isStandaloneSessionActive(s)) running++
  }

  return { running, waiting }
}

export function buildChatTodoRows(input: BuildChatTodosInput): BuiltChatTodos {
  const {
    decisions,
    items,
    sessions,
    todos,
    projects,
    bots,
    now,
    isItemRunning,
    labels = {},
  } = input
  const resolvedTz = resolveTodayTz(input.tz)
  const itemById = new Map<string, ChatTodoItemInput>()
  for (const it of items) itemById.set(it.id, it)
  const sessionById = new Map<string, SessionView>()
  for (const s of sessions) sessionById.set(s.id, s)
  const { bestActiveByItem, runningItemIds } = indexSessionsByItem(sessions)
  const projectById = new Map<string, ChatTodoProjectInput>()
  for (const p of projects) projectById.set(p.id, p)

  const projectInfo = (projectId: string | null) => {
    const p = projectId ? projectById.get(projectId) : undefined
    if (!p) return { projectId: null, projectName: null, projectTag: null }
    return { projectId: p.id, projectName: p.name, projectTag: projectTag(p.name) }
  }

  const formatQ = labels.formatDecisionQuestion ?? defaultDecisionQuestion
  const cleanQ = labels.cleanPermissionQuestion ?? ((x: string) => x)

  /* 1. 待我决定 */
  const decideCandidates: { row: ChatTodoRow; escalated: boolean }[] = []
  const decideItemIds = new Set<string>()
  const decideSessionIds = new Set<string>()
  for (const d of decisions) {
    const linked = d.item_id ? itemById.get(d.item_id) : undefined
    if (placement({ kind: "decision", decision: d, linkedItem: linked }, now, resolvedTz) !== "Left.Decide") {
      continue
    }
    if (linked) decideItemIds.add(linked.id)
    if (d.session_id) decideSessionIds.add(d.session_id)

    const session = d.session_id ? sessionById.get(d.session_id) : undefined
    const question = cleanQ(formatQ(d))
    const title = linked?.t || session?.title || question || labels.orphanTitle || d.id
    const isMessageSubject = d.subject_type === "chan_message" || d.subject_type === "mail_draft"
    const isDraftApproval = isMessageSubject && d.kind === "approve" && Boolean(d.draft?.trim())
    const isSendFailure = isMessageSubject && d.kind === "fail"
    const isSendUnknown = isSendFailure && (
      (d.subject_type === "chan_message" && d.options.includes(CHAN_UNKNOWN_SEND_OPTION)) ||
      (d.subject_type === "mail_draft" && d.options.includes(MAIL_UNKNOWN_SEND_OPTION))
    )
    const note = isDraftApproval
      ? (labels.draftReady ?? "Draft ready")
      : isSendUnknown
        ? (labels.sendUnknown ?? "May have been sent, checking")
        : isSendFailure
          ? (labels.sendFailed ?? "Not sent")
          : (question && question !== title ? question : "")
    const proj = projectInfo(linked?.project ?? (session ? matchSessionProject(session.cwd, projects) : null))
    const srcKind = sourceKindForDecision(d.subject_type, d.space_id, linked?.source)
    const harness = visibleHarness(
      session?.harness,
      session?.bot_id ?? linked?.b ?? d.requested_by,
      bots,
    )
    const href = linked
      ? `#/items/${linked.id}`
      : session
        ? `#/sessions/${session.id}`
        : inboxDecisionHref(d.id)
    const escalated = isDecideEscalated(d)

    decideCandidates.push({
      escalated,
      row: {
        key: `decision:${d.id}`,
        group: "decide",
        entityKind: "decision",
        entityId: d.id,
        itemId: linked?.id ?? null,
        sessionId: session?.id ?? null,
        title,
        note,
        ...proj,
        sourceKind: srcKind,
        href,
        harness,
        time: decisionTime(d.created, now, resolvedTz),
        dueUrgent: false,
        urgent: true,
        urgentDetail: note || undefined,
        sortAt: d.created,
        priorityRank: escalated ? 0 : 1,
      },
    })
  }

  /* 2. 我的待办、Steve 目标（进行中）& 4a. 今日完成个人待办 (solely via placement()) */
  const openMineTodos: Todo[] = []
  const runningSteveGoals: Todo[] = []
  const closedToday: ChatTodoRow[] = []
  for (const td of todos ?? []) {
    const slot = placement({ kind: "todo", todo: td }, now, resolvedTz)
    if (slot === "Left.Running") {
      runningSteveGoals.push(td)
      continue
    }
    if (slot === "Left.DoneToday") {
      const closedAt = td.closed ?? td.updated
      const linked = td.item_id ? itemById.get(td.item_id) : undefined
      const proj = projectInfo(linked?.project ?? null)
      const src = sourceKindForTodo(td)
      const firstSource = td.sources?.[0]
      closedToday.push({
        key: `done:todo:${td.id}`,
        group: "done",
        entityKind: "todo",
        entityId: td.id,
        itemId: linked?.id ?? null,
        sessionId: null,
        title: td.text,
        note: linked ? `${linked.id}` : "",
        ...proj,
        sourceKind: src.kind,
        sourceLabel: src.label,
        sourceHref: safeTodoLink(td.source_link) ?? safeTodoLink(firstSource?.href),
        sourceAccount: firstSource?.account ?? null,
        isInferred: isInferredTodo(td),
        doneBy: isClosedBySource(td) ? "source" : "you",
        doneLabel: td.source_closed_label ?? undefined,
        href: `#/todos/${td.id}`,
        harness: null,
        time: { kind: "hm", at: closedAt },
        dueUrgent: false,
        urgent: false,
        todo: td,
        sortAt: closedAt,
        priorityRank: 0,
      })
      continue
    }
    if (slot === "Left.Mine") {
      openMineTodos.push(td)
    }
  }
  openMineTodos.sort(byUrgency)
  const todo: ChatTodoRow[] = openMineTodos.map((td) => {
    const linked = td.item_id ? itemById.get(td.item_id) : undefined
    const proj = projectInfo(linked?.project ?? null)
    const src = sourceKindForTodo(td)
    const firstSource = td.sources?.[0]
    const note = linked
      ? (linked.t ? `${linked.id} · ${linked.t}` : linked.id)
      : (td.matter?.title && td.matter.title !== src.label ? td.matter.title : (td.parent?.text ?? ""))
    return {
      key: `todo:${td.id}`,
      group: "todo",
      entityKind: "todo",
      entityId: td.id,
      itemId: linked?.id ?? null,
      sessionId: null,
      title: td.text,
      note,
      ...proj,
      sourceKind: src.kind,
      sourceLabel: src.label,
      sourceHref: safeTodoLink(td.source_link) ?? safeTodoLink(firstSource?.href),
      sourceAccount: firstSource?.account ?? null,
      isInferred: isInferredTodo(td),
      goalProgress: td.kind === "goal" && td.progress ? { done: td.progress.done, total: td.progress.total } : null,
      href: `#/todos/${td.id}`,
      harness: null,
      time: td.kind === "goal" ? { kind: "none" } : { kind: "due", due: td.due, dueDate: td.due_date },
      dueUrgent: false,
      urgent: false,
      todo: td,
      sortAt: td.due ?? td.updated,
      priorityRank: 0,
    }
  })

  /* 3. 进行中（Steve 目标 + 运行中事项 + 独立运行中会话）、没人在做（active 但 idle）、异常回流待我决定 & 今日已完成事项 */
  const running: ChatTodoRow[] = []
  const idle: ChatTodoRow[] = []

  const synthesizeGoalSummary = (goal: Todo): GoalSummary => {
    if (goal.goal_summary) return goal.goal_summary
    const children = (todos ?? []).filter((c) => c.parent?.id === goal.id && c.assignee === "steve")
    const steps: GoalStepPreview[] = children.map((c) => ({
      id: c.id,
      text: c.text,
      state:
        c.step_state ??
        (c.state === "done"
          ? { state: "done" }
          : c.state === "dropped"
            ? { state: "cancelled" }
            : { state: "not_started" }),
      item_id: c.item_id ?? undefined,
      waits: c.waits ?? [],
      updated_at: c.updated,
    }))
    const done_steps = steps.filter((s) => s.state.state === "done").length
    const needs_owner_count = steps.filter((s) => s.state.state === "needs_owner").length
    const stuck_count = steps.filter((s) => s.state.state === "stuck").length
    const cancelled_count = steps.filter((s) => s.state.state === "cancelled").length
    const top_state: StepState =
      stuck_count > 0
        ? { state: "stuck" }
        : needs_owner_count > 0
          ? { state: "needs_owner" }
          : cancelled_count > 0
            ? { state: "cancelled" }
            : (steps[0]?.state ?? { state: "not_started" })
    const preview_step =
      steps.find((s) => s.state.state === "stuck") ??
      steps.find((s) => s.state.state === "needs_owner") ??
      steps.find((s) => s.state.state === "running") ??
      steps.find((s) => s.state.state !== "done" && s.state.state !== "cancelled") ??
      steps[0]
    return {
      goal_id: goal.id,
      done_steps,
      total_steps: steps.length || goal.progress?.total || 0,
      needs_owner_count,
      stuck_count,
      cancelled_count,
      top_state,
      preview_step,
      steps,
    }
  }

  for (const td of runningSteveGoals) {
    const summary = synthesizeGoalSummary(td)
    const previewStep = STEP_PREVIEW_PER_GOAL > 0 ? (summary.preview_step ?? summary.steps[0] ?? null) : null
    const linkedItemId = td.item_id ?? previewStep?.item_id ?? summary.steps.find((s) => s.item_id)?.item_id ?? null
    const linked = linkedItemId ? itemById.get(linkedItemId) : undefined
    const proj = projectInfo(linked?.project ?? null)
    const src = sourceKindForTodo(td)
    const firstSource = td.sources?.[0]
    const withSummary = td.goal_summary ? td : { ...td, goal_summary: summary }
    const hasException = isGoalException(withSummary)
    const exceptionRank = goalExceptionRank(withSummary)
    running.push({
      key: `todo:${td.id}`,
      group: "running",
      entityKind: "todo",
      entityId: td.id,
      itemId: null,
      sessionId: null,
      title: td.text,
      note: previewStep?.item_title || previewStep?.text || "",
      ...proj,
      sourceKind: src.kind,
      sourceLabel: src.label,
      sourceHref: firstSource?.href ?? null,
      sourceAccount: firstSource?.account ?? null,
      goalProgress: { done: summary.done_steps, total: summary.total_steps },
      steveGoal: {
        goalId: td.id,
        summary,
        hasException,
        exceptionRank,
        needsYouCount: summary.needs_owner_count,
        stuckCount: summary.stuck_count,
        cancelledCount: summary.cancelled_count,
        previewStep,
        childSteps: summary.steps,
      },
      href: `#/todos/${td.id}`,
      harness: null,
      time: { kind: "none" },
      dueUrgent: false,
      urgent: hasException,
      todo: td,
      sortAt: td.updated,
      priorityRank: exceptionRank,
    })
  }

  for (const item of items) {
    if (item.arch) continue
    if (isFoldedDigestItem(item, itemById)) continue
    const live = isItemRunning ? isItemRunning(item.id) : runningItemIds.has(item.id)
    const slot = placement(
      { kind: "item", item, live, hasOpenDecision: decideItemIds.has(item.id) },
      now,
      resolvedTz,
    )
    if (slot === "None") continue
    const state = itemState(item, live)
    const proj = projectInfo(item.project)
    if (slot === "Left.DoneToday") {
      const key = `done:item:${item.id}`
      closedToday.push({
        key,
        group: "done",
        entityKind: "item",
        entityId: item.id,
        itemId: item.id,
        sessionId: item.ss?.[0] ?? null,
        title: item.t,
        note: item.id,
        ...proj,
        sourceKind: sourceKindForItem(item.source),
        doneBy: "item",
        href: `#/items/${item.id}`,
        harness: visibleHarness(null, item.b, bots),
        time: { kind: "hm", at: item.updated },
        dueUrgent: false,
        urgent: false,
        sortAt: item.updated,
        priorityRank: 0,
      })
      continue
    }

    const active = bestActiveByItem.get(item.id)
    const step = item.planTotal ? (labels.stepText?.(item.planDone ?? 0, item.planTotal) ?? `${item.planDone ?? 0}/${item.planTotal}`) : ""
    const rawProgress = item.progress.trim()

    if (slot === "Left.Decide") {
      const waitQ = item.waits?.[0]?.q ? cleanQ(item.waits[0].q) : ""
      const fallbackState = labels.itemStateText?.(state.kind) ?? state.kind
      const note = waitQ || rawProgress || fallbackState
      const updatedAt = item.updated || item.created
      decideCandidates.push({
        escalated: false,
        row: {
          key: `item:${item.id}`,
          group: "decide",
          entityKind: "item",
          entityId: item.id,
          itemId: item.id,
          sessionId: active?.id ?? item.ss?.[0] ?? null,
          title: item.t,
          note,
          ...proj,
          sourceKind: sourceKindForItem(item.source),
          href: `#/items/${item.id}`,
          harness: visibleHarness(active?.harness, active?.bot_id ?? item.b, bots),
          time: decisionTime(updatedAt, now, resolvedTz),
          dueUrgent: false,
          urgent: true,
          urgentDetail: note || undefined,
          sortAt: updatedAt,
          priorityRank: 2,
        },
      })
      continue
    }

    if (slot === "Left.Idle") {
      const idleLabel = labels.idleNote ?? "No one working on it"
      const stalledAt = item.updated || item.created
      idle.push({
        key: `item:${item.id}`,
        group: "idle",
        entityKind: "item",
        entityId: item.id,
        itemId: item.id,
        sessionId: item.ss?.[0] ?? null,
        title: item.t,
        note: step ? `${idleLabel} · ${step}` : idleLabel,
        ...proj,
        sourceKind: sourceKindForItem(item.source),
        href: `#/items/${item.id}`,
        harness: visibleHarness(null, item.b, bots),
        time: decisionTime(stalledAt, now, resolvedTz),
        dueUrgent: false,
        urgent: false,
        sortAt: stalledAt,
        priorityRank: 0,
      })
      continue
    }

    const fallbackState = labels.itemStateText?.(state.kind) ?? state.kind
    const note = rawProgress
      ? (step && !rawProgress.includes(step) ? `${rawProgress} · ${step}` : rawProgress)
      : (step || fallbackState)
    const startedAt = active ? (active.created || active.updated) : (item.created || item.updated)
    running.push({
      key: `item:${item.id}`,
      group: "running",
      entityKind: "item",
      entityId: item.id,
      itemId: item.id,
      sessionId: active?.id ?? item.ss?.[0] ?? null,
      title: item.t,
      note,
      ...proj,
      sourceKind: sourceKindForItem(item.source),
      href: `#/items/${item.id}`,
      harness: visibleHarness(active?.harness, active?.bot_id ?? item.b, bots),
      time: runningTime(startedAt, now),
      dueUrgent: false,
      urgent: false,
      sortAt: startedAt,
      priorityRank: 4,
    })
  }

  for (const s of sessions) {
    if (
      placement({ kind: "session", session: s, hasOpenDecision: decideSessionIds.has(s.id) }, now, resolvedTz) !==
      "Left.Running"
    ) {
      continue
    }
    const proj = projectInfo(matchSessionProject(s.cwd, projects))
    const note = [visibleHarness(s.harness, s.bot_id, bots), s.model].filter(Boolean).join(" · ") || labels.runningStateText || ""
    const startedAt = s.created || s.updated
    running.push({
      key: `session:${s.id}`,
      group: "running",
      entityKind: "session",
      entityId: s.id,
      itemId: null,
      sessionId: s.id,
      title: s.title || s.id,
      note,
      ...proj,
      sourceKind: "session",
      href: `#/sessions/${s.id}`,
      harness: visibleHarness(s.harness, s.bot_id, bots),
      time: runningTime(startedAt, now),
      dueUrgent: false,
      urgent: false,
      sortAt: s.updated || s.created,
      priorityRank: 4,
    })
  }
  decideCandidates.sort(
    (a, b) =>
      Number(b.escalated) - Number(a.escalated) ||
      a.row.priorityRank - b.row.priorityRank ||
      b.row.sortAt - a.row.sortAt ||
      a.row.entityId.localeCompare(b.row.entityId),
  )
  const decide = decideCandidates.map((x) => x.row)
  const byRecent = (a: ChatTodoRow, b: ChatTodoRow) =>
    a.priorityRank - b.priorityRank || b.sortAt - a.sortAt || a.key.localeCompare(b.key)
  running.sort(byRecent)
  idle.sort(byRecent)

  const byClosedDesc = (a: ChatTodoRow, b: ChatTodoRow) => b.sortAt - a.sortAt || a.key.localeCompare(b.key)
  const doneToday = [...closedToday].sort(byClosedDesc)

  /* Project counts across all 4 open groups — fixed alphabetical order regardless of count */
  const openRows = [...decide, ...todo, ...running, ...idle]
  const countsByProject = new Map<string, number>()
  let unattachedOpenCount = 0
  for (const r of openRows) {
    if (r.projectId) countsByProject.set(r.projectId, (countsByProject.get(r.projectId) ?? 0) + 1)
    else unattachedOpenCount++
  }

  const projectOptions: ProjectOption[] = projects
    .filter((p) => !p.archived || (countsByProject.get(p.id) ?? 0) > 0)
    .map((p) => ({
      id: p.id,
      name: p.name,
      tag: projectTag(p.name),
      openCount: countsByProject.get(p.id) ?? 0,
    }))
    .sort((a, b) => a.name.localeCompare(b.name) || a.id.localeCompare(b.id))

  return {
    decide,
    todo,
    running,
    idle,
    doneToday,
    runningHasException: running.some((r) => Boolean(r.steveGoal?.hasException)),
    projects: projectOptions,
    unattachedOpenCount,
    totalOpenCount: openRows.length,
  }
}

function matchesProjectFilter(row: ChatTodoRow, filter: ProjectFilter): boolean {
  if (filter.kind === "all") return true
  if (filter.kind === "none") return row.projectId === null
  return row.projectId === filter.projectId
}

export function applyProjectFilterAndCap(
  built: BuiltChatTodos,
  filter: ProjectFilter,
  expandedGroups: ReadonlySet<ChatTodoGroupId>,
  limit = GROUP_VISIBLE_LIMIT,
): ChatTodosSnapshot {
  const openGroups: { id: Exclude<ChatTodoGroupId, "done">; rows: ChatTodoRow[] }[] = [
    { id: "decide", rows: built.decide },
    { id: "todo", rows: built.todo },
    { id: "running", rows: built.running },
    { id: "idle", rows: built.idle },
  ]
  let hiddenOtherProjects = 0
  let hiddenUnattached = 0
  let runningHasException = false

  const groups: FilteredGroup[] = openGroups.map(({ id, rows }) => {
    const matching: ChatTodoRow[] = []
    const foldedUrgent: ChatTodoRow[] = []
    for (const r of rows) {
      if (matchesProjectFilter(r, filter)) {
        matching.push(r)
      } else if (id === "decide" || (id === "todo" && r.dueUrgent)) {
        foldedUrgent.push(r)
      } else if (r.projectId) {
        hiddenOtherProjects++
      } else {
        hiddenUnattached++
      }
    }
    if (id === "running") {
      runningHasException = matching.some((r) => Boolean(r.steveGoal?.hasException))
    }
    const expanded = expandedGroups.has(id)
    const groupCap = id === "decide" ? Math.min(limit, DECIDE_VISIBLE_MAX) : limit
    let visibleRows: ChatTodoRow[]
    if (expanded) {
      visibleRows = matching
    } else if (id === "running") {
      visibleRows = []
      let steveGoalsShown = 0
      for (const row of matching) {
        if (visibleRows.length >= groupCap) break
        if (row.steveGoal) {
          if (steveGoalsShown >= STEVE_GOALS_VISIBLE_MAX) continue
          steveGoalsShown++
        }
        visibleRows.push(row)
      }
    } else {
      visibleRows = matching.slice(0, groupCap)
    }
    const overflowCount = Math.max(0, matching.length - visibleRows.length)
    return {
      id,
      visibleRows,
      totalMatching: matching.length,
      overflowCount,
      foldedUrgent,
    }
  })

  const doneTodayCount = built.doneToday.length
  const visibleDoneToday = expandedGroups.has("done")
    ? built.doneToday
    : built.doneToday.slice(0, DONE_VISIBLE_MAX)
  const doneOverflowCount = Math.max(0, built.doneToday.length - visibleDoneToday.length)

  return {
    groups,
    doneToday: built.doneToday,
    visibleDoneToday,
    doneOverflowCount,
    doneTodayCount,
    runningHasException,
    projects: built.projects,
    unattachedOpenCount: built.unattachedOpenCount,
    totalOpenCount: built.totalOpenCount,
    totalDecideCount: built.decide.length,
    hiddenOtherProjects,
    hiddenUnattached,
  }
}

function filterStorageKey(workspaceId: string): string {
  return `${FILTER_STORAGE_PREFIX}${workspaceId}`
}

export type StoredProjectFilterEntry = {
  filter: ProjectFilter
  savedAt: number | null
}

export function isProjectFilterExpired(savedAt: number | null, now = Date.now()): boolean {
  return savedAt !== null && now - savedAt > FILTER_TTL_MS
}

export function readStoredProjectFilterEntry(
  storage: StorageLike | null | undefined,
  workspaceId: string | null | undefined,
  now = Date.now(),
): StoredProjectFilterEntry {
  if (!storage || !workspaceId) return { filter: { kind: "all" }, savedAt: null }
  const key = filterStorageKey(workspaceId)
  try {
    const raw = storage.getItem(key)
    if (!raw) return { filter: { kind: "all" }, savedAt: null }
    const parsed = JSON.parse(raw) as { kind?: unknown; projectId?: unknown; savedAt?: unknown }
    if (typeof parsed.savedAt !== "number" || now - parsed.savedAt > FILTER_TTL_MS) {
      try {
        storage.removeItem(key)
      } catch {
        /* ignore storage errors */
      }
      return { filter: { kind: "all" }, savedAt: null }
    }
    if (parsed.kind === "none") return { filter: { kind: "none" }, savedAt: parsed.savedAt }
    if (parsed.kind === "project" && typeof parsed.projectId === "string" && parsed.projectId.trim()) {
      return { filter: { kind: "project", projectId: parsed.projectId }, savedAt: parsed.savedAt }
    }
    return { filter: { kind: "all" }, savedAt: null }
  } catch {
    return { filter: { kind: "all" }, savedAt: null }
  }
}

export function readStoredProjectFilter(
  storage: StorageLike | null | undefined,
  workspaceId: string | null | undefined,
  now = Date.now(),
): ProjectFilter {
  return readStoredProjectFilterEntry(storage, workspaceId, now).filter
}

export function writeStoredProjectFilter(
  storage: StorageLike | null | undefined,
  workspaceId: string | null | undefined,
  filter: ProjectFilter,
  now = Date.now(),
): void {
  if (!storage || !workspaceId) return
  const key = filterStorageKey(workspaceId)
  try {
    if (filter.kind === "all") {
      storage.removeItem(key)
      return
    }
    storage.setItem(key, JSON.stringify({ ...filter, savedAt: now }))
  } catch {
    /* ignore storage quota / restricted context */
  }
}

export function reconcileProjectFilter(
  filter: ProjectFilter,
  knownProjectIds: ReadonlySet<string>,
): ProjectFilter {
  if (filter.kind !== "project") return filter
  return knownProjectIds.has(filter.projectId) ? filter : { kind: "all" }
}
