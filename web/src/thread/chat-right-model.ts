/* Pure data and layout logic for the Chat page right rail (UX v2 Phase 1 C2).
 * Kept free of React, DOM, and i18n runtime imports so Node unit tests exercise the exact production logic. */
import {
  dayIn,
  hmIn,
  isBannerEvent,
  isMeeting,
  isoWeekday,
  layoutDay,
  onDay,
  plusDays,
  resolveTodayTz,
  safeUrl,
  todayKeyIn,
  type CalEvent,
} from "../calendar/model.ts"
import { isSnoozed, type Todo } from "../todos/model.ts"
import type { Ev } from "../data/transcript-model.ts"
import { describeSteveTool, unwrapSteveTool } from "../data/steve-tool-display.ts"
import type { ItemOriginView } from "../gen/ItemOriginView.ts"
import type { Out, Rel } from "../store.ts"
import type { ChatTodoRow } from "./chat-todos-model.ts"

export const CHAT_RIGHT_SELECTION_TTL_MS = 4 * 60 * 60 * 1000
export const CHAT_RIGHT_SELECTION_PREFIX = "steve-chat-right-selection:"
export const TIMELINE_DEFAULT_START_HOUR = 9
export const TIMELINE_DEFAULT_END_HOUR = 19
export const TIMELINE_HOUR_HEIGHT_PX = 40
export const TIMELINE_PX_PER_MIN = TIMELINE_HOUR_HEIGHT_PX / 60
/** Minimum visual height (px) of a timed calendar event block (~33 min on a 40 px/hr grid). */
export const TIMELINE_EVENT_MIN_HEIGHT_PX = 22
/** Threshold height (px) below which timed calendar events switch to compact inline layout. */
export const TIMELINE_EVENT_COMPACT_HEIGHT_PX = 36

export const ACTION_ROW_HEIGHT_PX = 24
export const ACTION_ROW_GAP_PX = 4
export const ACTION_DEFAULT_VISIBLE_COUNT = 4
export const MIN_VISIBLE_ACTIONS = 2
export const MAX_VISIBLE_ACTIONS = 28
/** Eagerly fetch diffs for only the first N changed files; the rest load lazily on scroll or click. */
export const INITIAL_EAGER_DIFF_FILES = 3
/** Hide static hour labels within this many minutes of the red now indicator to avoid label collision. */
export const NOW_LABEL_COLLISION_MIN = 22

/** Tuple layout of `Item["tl"]` produced in `store.ts` (`mapItem`). */
const TL_TAG = 0
const TL_TEXT = 1
const TL_ID = 7
const TL_TS = 8
const TL_KIND = 10

const DISPLAYABLE_TIMELINE_KINDS: ReadonlySet<string> = new Set(["progress", "me", "sys", "session"])

export type ChatRightTab = "overview" | "changes"

export type SelectedChatTarget = {
  key: string
  entityKind: ChatTodoRow["entityKind"]
  entityId: string
  itemId: string | null
  sessionId: string | null
  tab: ChatRightTab
}

export type StorageLike = {
  getItem: (key: string) => string | null
  setItem: (key: string, value: string) => void
  removeItem: (key: string) => void
}

export type ChatTargetAvailability = {
  ready: boolean
  todosReady: boolean
  itemIds: ReadonlySet<string>
  decisionIds: ReadonlySet<string>
  todoIds: ReadonlySet<string>
  sessionIds: ReadonlySet<string>
}

export function selectionStorageKey(workspaceId: string): string {
  return `${CHAT_RIGHT_SELECTION_PREFIX}${workspaceId}`
}

export function targetFromTodoRow(
  row: ChatTodoRow,
  previous?: SelectedChatTarget | null,
): SelectedChatTarget {
  return {
    key: row.key,
    entityKind: row.entityKind,
    entityId: row.entityId,
    itemId: row.itemId ?? (row.entityKind === "item" ? row.entityId : null),
    sessionId: row.sessionId ?? (row.entityKind === "session" ? row.entityId : null),
    tab: previous?.key === row.key ? previous.tab : "overview",
  }
}

export function targetFromItemId(
  itemId: string,
  opts?: {
    decisionId?: string | null
    sessionId?: string | null
    doneToday?: boolean
    previous?: SelectedChatTarget | null
  },
): SelectedChatTarget {
  const decisionId = opts?.decisionId ?? null
  if (decisionId) {
    const key = `decision:${decisionId}`
    return {
      key,
      entityKind: "decision",
      entityId: decisionId,
      itemId,
      sessionId: opts?.sessionId ?? null,
      tab: opts?.previous?.key === key ? opts.previous.tab : "overview",
    }
  }
  const key = opts?.doneToday ? `done:item:${itemId}` : `item:${itemId}`
  return {
    key,
    entityKind: "item",
    entityId: itemId,
    itemId,
    sessionId: opts?.sessionId ?? null,
    tab: opts?.previous?.key === key ? opts.previous.tab : "overview",
  }
}

export type StoredChatTargetEntry = {
  target: SelectedChatTarget | null
  savedAt: number | null
}

export function isChatTargetExpired(savedAt: number | null, now = Date.now()): boolean {
  return savedAt !== null && now - savedAt > CHAT_RIGHT_SELECTION_TTL_MS
}

function tryRemoveKey(storage: StorageLike, key: string): void {
  try {
    storage.removeItem(key)
  } catch {
    /* ignore storage errors */
  }
}

export function readStoredChatTargetEntry(
  storage: StorageLike | null | undefined,
  workspaceId: string | null | undefined,
  now = Date.now(),
): StoredChatTargetEntry {
  if (!storage || !workspaceId) return { target: null, savedAt: null }
  const key = selectionStorageKey(workspaceId)
  try {
    const raw = storage.getItem(key)
    if (!raw) return { target: null, savedAt: null }
    const parsed = JSON.parse(raw) as {
      savedAt?: unknown
      target?: Partial<SelectedChatTarget> | null
    }
    if (typeof parsed.savedAt !== "number" || now - parsed.savedAt > CHAT_RIGHT_SELECTION_TTL_MS) {
      tryRemoveKey(storage, key)
      return { target: null, savedAt: null }
    }
    const t = parsed.target
    if (
      !t ||
      typeof t.key !== "string" ||
      !t.key ||
      (t.entityKind !== "decision" && t.entityKind !== "todo" && t.entityKind !== "item" && t.entityKind !== "session") ||
      typeof t.entityId !== "string" ||
      !t.entityId
    ) {
      tryRemoveKey(storage, key)
      return { target: null, savedAt: null }
    }
    return {
      target: {
        key: t.key,
        entityKind: t.entityKind,
        entityId: t.entityId,
        itemId: typeof t.itemId === "string" && t.itemId ? t.itemId : null,
        sessionId: typeof t.sessionId === "string" && t.sessionId ? t.sessionId : null,
        tab: t.tab === "changes" ? "changes" : "overview",
      },
      savedAt: parsed.savedAt,
    }
  } catch {
    tryRemoveKey(storage, key)
    return { target: null, savedAt: null }
  }
}

export function readStoredChatTarget(
  storage: StorageLike | null | undefined,
  workspaceId: string | null | undefined,
  now = Date.now(),
): SelectedChatTarget | null {
  return readStoredChatTargetEntry(storage, workspaceId, now).target
}

export function writeStoredChatTarget(
  storage: StorageLike | null | undefined,
  workspaceId: string | null | undefined,
  target: SelectedChatTarget | null,
  now = Date.now(),
): void {
  if (!storage || !workspaceId) return
  const key = selectionStorageKey(workspaceId)
  try {
    if (!target) {
      storage.removeItem(key)
      return
    }
    storage.setItem(key, JSON.stringify({ savedAt: now, target }))
  } catch {
    /* ignore quota/security errors */
  }
}

export function reconcileSelectedChatTarget(
  target: SelectedChatTarget | null,
  availability: ChatTargetAvailability,
): SelectedChatTarget | null {
  if (!target || !availability.ready) return target
  if (target.entityKind === "item") {
    return availability.itemIds.has(target.entityId) ? target : null
  }
  if (target.entityKind === "decision") {
    if (availability.decisionIds.has(target.entityId)) return target
    if (target.itemId && availability.itemIds.has(target.itemId)) return target
    return null
  }
  if (target.entityKind === "todo") {
    if (!availability.todosReady) return target
    if (availability.todoIds.has(target.entityId)) return target
    if (target.itemId && availability.itemIds.has(target.itemId)) return target
    return null
  }
  if (target.entityKind === "session") {
    return availability.sessionIds.has(target.entityId) ? target : null
  }
  return null
}

/* ───────── Overview data selectors ───────── */

export type NormalizedTimelineEntry = {
  id?: number | string
  kind: string
  text: string
  ts: number
}

export function normalizeItemTimeline(tl: readonly unknown[]): NormalizedTimelineEntry[] {
  const entries: NormalizedTimelineEntry[] = []
  for (let i = 0; i < tl.length; i++) {
    const raw = tl[i]
    if (!Array.isArray(raw)) continue
    const tag = raw[TL_TAG]
    if (tag === "sess" || tag === "reply") continue
    const text = typeof raw[TL_TEXT] === "string" ? raw[TL_TEXT].trim() : ""
    if (!text) continue
    const ts = typeof raw[TL_TS] === "number" ? raw[TL_TS] : 0
    const kind = typeof raw[TL_KIND] === "string" ? raw[TL_KIND] : String(tag ?? "sys")
    const id = typeof raw[TL_ID] === "number" || typeof raw[TL_ID] === "string" ? raw[TL_ID] : `tl-${i}`
    entries.push({ id, kind, text, ts })
  }
  return entries
}

export type ItemOriginInfo = {
  kind?: string
  label?: string
  text: string
  author?: string
  created?: number
  href?: string | null
}

export type OriginMessageLike = {
  id?: string
  k?: string
  t?: string
  created?: number
}

export function extractItemOrigin(params: {
  originMsgId?: string | null
  messages: readonly OriginMessageLike[]
  serverOrigin?: ItemOriginView | null
}): ItemOriginInfo | null {
  const originId = params.originMsgId?.trim()
  if (originId) {
    const match = params.messages.find((m) => m.id === originId)
    const msgText = (match?.t ?? "").trim()
    if (match && msgText) {
      return {
        ...(params.serverOrigin?.kind ? { kind: params.serverOrigin.kind } : {}),
        ...(params.serverOrigin?.label ? { label: params.serverOrigin.label } : {}),
        text: msgText,
        author: match.k,
        created: match.created,
        ...(params.serverOrigin?.href !== undefined ? { href: params.serverOrigin.href } : {}),
      }
    }
  }
  const srv = params.serverOrigin
  if (srv && (srv.text.trim() || srv.label.trim())) {
    return {
      kind: srv.kind,
      label: srv.label,
      text: srv.text.trim() || srv.label,
      ...(srv.author != null ? { author: srv.author } : {}),
      ...(srv.created != null ? { created: srv.created } : {}),
      href: srv.href ?? null,
    }
  }
  return null
}

export type ItemPrSummary = {
  id: string
  title: string
  url: string | null
}

export type ItemReleaseBadge = {
  tone: Rel["tone"]
  label: string
}

export type PartitionedItemOutputs = {
  prs: ItemPrSummary[]
  others: Out[]
  release: ItemReleaseBadge | null
}

export function partitionItemOutputs(params: {
  outs: readonly Out[]
  rel?: Rel | null
}): PartitionedItemOutputs {
  const prs: ItemPrSummary[] = []
  const others: Out[] = []
  for (let i = 0; i < params.outs.length; i++) {
    const out = params.outs[i]
    const [kind, rawTitle, location, artId] = out
    if (kind.toLowerCase() === "pr") {
      const title = rawTitle.trim()
      if (!title) continue
      prs.push({
        id: artId?.trim() || `pr-${i}`,
        title,
        url: safeUrl(location),
      })
    } else {
      others.push(out)
    }
  }
  const relLabel = params.rel?.text?.trim() ?? ""
  const release = relLabel && params.rel ? { tone: params.rel.tone, label: relLabel } : null
  return { prs, others, release }
}

export type RecentAction = {
  id: string
  source: "tool" | "timeline"
  kind: string
  tool?: string
  verb: string
  target: string
  added: number
  removed: number
  delta: string | null
  failed: boolean
  live: boolean
  at: number | null
}

export function extractRecentActions(
  evGroups: readonly (readonly Ev[])[],
  timeline?: readonly { id?: number | string; kind: string; text: string; ts: number }[],
): RecentAction[] {
  const out: RecentAction[] = []
  for (let gIdx = evGroups.length - 1; gIdx >= 0; gIdx--) {
    const events = evGroups[gIdx]
    for (let eIdx = events.length - 1; eIdx >= 0; eIdx--) {
      const e = events[eIdx]
      if (e[0] !== "tool") continue
      const isSteve = e[1] === "steve"
      const unwrapped = isSteve ? unwrapSteveTool(String(e[9] ?? e[2] ?? ""), e[14]) : null
      const rawTarget = e[3] && e[3] !== "Steve" ? String(e[3]) : ""
      const steveDesc = unwrapped ? describeSteveTool(unwrapped.tool, unwrapped.args, rawTarget) : ""
      const rawVerb = String(e[2] || "").trim()
      const verb = isSteve
        ? (rawVerb && rawVerb !== "Steve" && rawVerb !== "steve_tool_call" && unwrapped?.tool === e[9]
            ? rawVerb
            : unwrapped?.tool || String(e[9] || "").trim())
        : (rawVerb || String(e[9] || "").trim())
      const target = (rawTarget || String(e[10] ?? "") || steveDesc || String(e[11] ?? "")).trim()
      if (!verb && !target) continue
      const added = typeof e[6] === "number" ? e[6] : 0
      const removed = typeof e[7] === "number" ? e[7] : 0
      const delta =
        added > 0 && removed > 0
          ? `+${added} \u2212${removed}`
          : added > 0
            ? `+${added}`
            : removed > 0
              ? `\u2212${removed}`
              : null
      out.push({
        id: e[15] || `tool-${gIdx}-${eIdx}`,
        source: "tool",
        kind: e[1] || "other",
        ...(unwrapped ? { tool: unwrapped.tool } : {}),
        verb: verb || e[1],
        target,
        added,
        removed,
        delta,
        failed: e[8] === 1,
        live: e[5] === 1,
        at: null,
      })
    }
  }
  if (out.length > 0) return out
  if (!timeline?.length) return []
  const fallback: RecentAction[] = []
  for (let i = timeline.length - 1; i >= 0; i--) {
    const entry = timeline[i]
    if (!DISPLAYABLE_TIMELINE_KINDS.has(entry.kind)) continue
    const text = entry.text.trim()
    if (!text) continue
    fallback.push({
      id: String(entry.id ?? `tl-${i}`),
      source: "timeline",
      kind: entry.kind,
      verb: entry.kind,
      target: text,
      added: 0,
      removed: 0,
      delta: null,
      failed: false,
      live: false,
      at: entry.ts || null,
    })
  }
  return fallback
}

export function computeVisibleActionCount(
  containerHeightPx: number,
  totalCount: number,
  rowHeightPx = ACTION_ROW_HEIGHT_PX,
  gapPx = ACTION_ROW_GAP_PX,
  minRows = MIN_VISIBLE_ACTIONS,
  maxRows = MAX_VISIBLE_ACTIONS,
): number {
  if (totalCount <= 0) return 0
  if (!Number.isFinite(containerHeightPx) || containerHeightPx <= 0) {
    return Math.min(totalCount, ACTION_DEFAULT_VISIBLE_COUNT)
  }
  const fit = Math.floor((containerHeightPx + gapPx) / (rowHeightPx + gapPx))
  const clamped = Math.max(minRows, Math.min(maxRows, fit))
  return Math.min(totalCount, clamped)
}

/* ───────── Diff hunk folding ───────── */

export type DiffHunk = {
  index: number
  header: string
  lines: string[]
  added: number
  removed: number
}

export function splitUnifiedDiffHunks(patch: string): DiffHunk[] {
  const normalized = patch.replace(/\r\n/g, "\n")
  if (!normalized.trim()) return []
  const rawLines = normalized.split("\n")
  if (rawLines.length > 0 && rawLines[rawLines.length - 1] === "") rawLines.pop()

  const hunks: DiffHunk[] = []
  let current: { header: string; lines: string[]; added: number; removed: number } | null = null
  const preamble: string[] = []

  const flush = () => {
    if (!current) return
    hunks.push({
      index: hunks.length,
      header: current.header,
      lines: current.lines,
      added: current.added,
      removed: current.removed,
    })
    current = null
  }

  for (const line of rawLines) {
    if (line.startsWith("@@")) {
      flush()
      current = { header: line, lines: [line], added: 0, removed: 0 }
      continue
    }
    if (!current) {
      preamble.push(line)
      continue
    }
    current.lines.push(line)
    if (line.startsWith("+")) current.added++
    else if (line.startsWith("-")) current.removed++
  }
  flush()

  if (hunks.length > 0) return hunks

  let added = 0
  let removed = 0
  for (const line of preamble) {
    if (line.startsWith("+") && !line.startsWith("+++")) added++
    else if (line.startsWith("-") && !line.startsWith("---")) removed++
  }
  return preamble.length
    ? [{ index: 0, header: "", lines: preamble, added, removed }]
    : []
}

export function summarizeFoldedHunks(foldedHunks: readonly DiffHunk[]): {
  count: number
  added: number
  removed: number
} {
  let added = 0
  let removed = 0
  for (const h of foldedHunks) {
    added += h.added
    removed += h.removed
  }
  return { count: foldedHunks.length, added, removed }
}

/* ───────── Today view model ───────── */

export type TodayTimedBlock = {
  id: string
  title: string
  location?: string
  startHm: string
  endHm: string
  topPx: number
  heightPx: number
  col: number
  cols: number
  span: number
  status: "past" | "current" | "upcoming"
}

export type TomorrowAgendaEntry = {
  key: string
  kind: "meeting" | "todo"
  title: string
  timeLabel: string
  note?: string
  href?: string
  urgent: boolean
  todo?: Todo
}

export type TodayTimelineModel = {
  tz: string
  todayDay: string
  tomorrowDay: string
  tomorrowWeekdayIdx: number
  startHour: number
  endHour: number
  hours: number[]
  nowMinutes: number
  showNowLine: boolean
  allDayEvents: CalEvent[]
  timedEvents: TodayTimedBlock[]
  tomorrowEntries: TomorrowAgendaEntry[]
}

function hmToMinutes(hm: string): number {
  const [h, m] = hm.split(":").map(Number)
  return (Number.isFinite(h) ? h : 0) * 60 + (Number.isFinite(m) ? m : 0)
}

export function buildTodayTimelineModel(input: {
  events: readonly CalEvent[]
  todos: readonly Todo[]
  nowMs: number
  tz?: string | null
}): TodayTimelineModel {
  const tz = resolveTodayTz(input.tz)
  const nowMs = input.nowMs
  const todayDay = todayKeyIn(nowMs, tz)
  const tomorrowDay = plusDays(todayDay, 1)
  const tomorrowWeekdayIdx = isoWeekday(tomorrowDay) % 7
  const nowMinutes = hmToMinutes(hmIn(nowMs, tz))

  const todayVisible = input.events.filter(
    (e) =>
      e.calendar.scope !== "subscribed" &&
      e.status !== "cancelled" &&
      e.my_rsvp !== "declined" &&
      onDay(e, todayDay, tz),
  )

  const allDayEvents = todayVisible.filter((e) => isBannerEvent(e))
  const placed = layoutDay(todayVisible, todayDay, tz)

  let minStartHour = TIMELINE_DEFAULT_START_HOUR
  let maxEndHour = TIMELINE_DEFAULT_END_HOUR
  for (const p of placed) {
    minStartHour = Math.min(minStartHour, Math.floor(p.top / 60))
    maxEndHour = Math.max(maxEndHour, Math.min(24, Math.ceil(p.bottom / 60)))
  }

  const startMin = minStartHour * 60
  const endMin = maxEndHour * 60
  const showNowLine = nowMinutes >= startMin && nowMinutes <= endMin

  const hours = Array.from(
    { length: Math.max(1, maxEndHour - minStartHour) },
    (_, i) => minStartHour + i,
  )

  const timedEvents: TodayTimedBlock[] = placed.map((p) => {
    const status: TodayTimedBlock["status"] =
      p.e.end_ms <= nowMs ? "past" : p.e.start_ms <= nowMs ? "current" : "upcoming"
    const topMin = Math.max(startMin, p.top)
    const bottomMin = Math.min(endMin, Math.max(p.bottom, p.top + 1))
    const topPx = (topMin - startMin) * TIMELINE_PX_PER_MIN
    const heightPx = Math.max(TIMELINE_EVENT_MIN_HEIGHT_PX, (bottomMin - topMin) * TIMELINE_PX_PER_MIN)
    return {
      id: p.e.id,
      title: p.e.title || "",
      location: p.e.location,
      startHm: hmIn(p.e.start_ms, tz),
      endHm: hmIn(p.e.end_ms, tz),
      topPx,
      heightPx,
      col: p.col,
      cols: p.cols,
      span: p.span,
      status,
    }
  })

  const tomorrowEvents = input.events
    .filter(
      (e) =>
        e.calendar.scope !== "subscribed" &&
        e.status !== "cancelled" &&
        e.my_rsvp !== "declined" &&
        onDay(e, tomorrowDay, tz) &&
        (isBannerEvent(e) || isMeeting(e)),
    )
    .sort((a, b) => Number(isBannerEvent(b)) - Number(isBannerEvent(a)) || a.start_ms - b.start_ms || a.id.localeCompare(b.id))

  const tomorrowMeetings: TomorrowAgendaEntry[] = tomorrowEvents.map((e) => ({
    key: `ev:${e.id}`,
    kind: "meeting",
    title: e.title || "",
    timeLabel: isBannerEvent(e) ? "" : `${hmIn(e.start_ms, tz)}`,
    note: e.location || undefined,
    urgent: e.my_rsvp === "needs_action",
  }))

  const tomorrowTodos: TomorrowAgendaEntry[] = input.todos
    .filter((td) => {
      if (td.kind !== "todo" || td.state !== "open" || isSnoozed(td, nowMs)) return false
      const d = td.due_date ?? (td.due != null ? dayIn(td.due, tz) : null)
      return d === tomorrowDay
    })
    .sort((a, b) => (a.due ?? Infinity) - (b.due ?? Infinity) || a.id.localeCompare(b.id))
    .map((td) => ({
      key: `td:${td.id}`,
      kind: "todo",
      title: td.text,
      timeLabel: td.due != null ? hmIn(td.due, tz) : "",
      note: td.matter?.title ?? undefined,
      href: `#/todos/${td.id}`,
      urgent: Boolean(td.star),
      todo: td,
    }))

  return {
    tz,
    todayDay,
    tomorrowDay,
    tomorrowWeekdayIdx,
    startHour: minStartHour,
    endHour: maxEndHour,
    hours,
    nowMinutes,
    showNowLine,
    allDayEvents,
    timedEvents,
    tomorrowEntries: [...tomorrowMeetings, ...tomorrowTodos],
  }
}
