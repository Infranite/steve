/* Pure data and layout logic for the Chat page right rail (UX v2 Phase 1 C2).
 * Kept free of React, DOM, and i18n runtime imports so Node unit tests exercise the exact production logic. */
import {
  browserTz,
  colorOf,
  dayIn,
  hmIn,
  isBannerEvent,
  isMeeting,
  isoWeekday,
  layoutDay,
  onDay,
  plusDays,
  type CalEvent,
} from "../calendar/model.ts"
import { isSnoozed, type Todo } from "../todos/model.ts"
import type { Ev } from "../data/transcript-model.ts"
import type { Out, Rel } from "../store.ts"
import type { ChatTodoRow } from "./chat-todos-model.ts"

export const CHAT_RIGHT_SELECTION_TTL_MS = 4 * 60 * 60 * 1000
export const CHAT_RIGHT_SELECTION_PREFIX = "steve-chat-right-selection:"
export const TIMELINE_DEFAULT_START_HOUR = 9
export const TIMELINE_DEFAULT_END_HOUR = 19
export const TIMELINE_HOUR_HEIGHT_PX = 40
export const ACTION_ROW_HEIGHT_PX = 24
export const ACTION_ROW_GAP_PX = 4
export const ACTION_DEFAULT_VISIBLE_COUNT = 4
export const MIN_VISIBLE_ACTIONS = 2
export const MAX_VISIBLE_ACTIONS = 28
export const DONE_MARKER_GAP_MIN = 18

const PR_URL_RE = /github\.com\/[^/\s]+\/[^/\s]+\/pull\/(\d+)/i
const PR_TITLE_PREFIX_RE = /^(?:PR\s*#\d+\s*[·:\uff1a-]\s*)/i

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
    if (Array.isArray(raw)) {
      const tag = raw[0]
      if (tag === "sess" || tag === "reply") continue
      const text = typeof raw[1] === "string" ? raw[1].trim() : ""
      if (!text) continue
      const ts = typeof raw[8] === "number" ? raw[8] : 0
      const kind = typeof raw[10] === "string" ? raw[10] : String(tag ?? "sys")
      const id = typeof raw[7] === "number" || typeof raw[7] === "string" ? raw[7] : `tl-${i}`
      entries.push({ id, kind, text, ts })
      continue
    }
    if (raw && typeof raw === "object") {
      const rec = raw as { id?: unknown; kind?: unknown; text?: unknown; ts?: unknown }
      const text = typeof rec.text === "string" ? rec.text.trim() : ""
      if (!text) continue
      entries.push({
        id: typeof rec.id === "number" || typeof rec.id === "string" ? rec.id : `tl-${i}`,
        kind: typeof rec.kind === "string" ? rec.kind : "sys",
        text,
        ts: typeof rec.ts === "number" ? rec.ts : 0,
      })
    }
  }
  return entries
}

export type ItemOriginInfo = {
  text: string
  author?: string
  created?: number
}

export type OriginMessageLike = {
  id?: string
  author?: string
  k?: string
  text?: string
  t?: string
  created?: number
}

export function extractItemOrigin(params: {
  originMsgId?: string | null
  messages: readonly OriginMessageLike[]
  goals?: readonly string[]
  timeline?: readonly NormalizedTimelineEntry[]
}): ItemOriginInfo | null {
  const originId = params.originMsgId?.trim()
  if (originId) {
    const match = params.messages.find((m) => m.id === originId)
    const msgText = (match?.t ?? match?.text ?? "").trim()
    if (match && msgText) {
      return { text: msgText, author: match.author ?? match.k, created: match.created }
    }
  }
  const fromTimeline = params.timeline?.find(
    (entry) => (entry.kind === "origin" || entry.kind === "goal") && entry.text.trim(),
  )
  if (fromTimeline) {
    return { text: fromTimeline.text.trim(), created: fromTimeline.ts }
  }
  const goal = params.goals?.find((g) => g.trim())?.trim()
  if (goal) return { text: goal }
  return null
}

export type ItemPrSummary = {
  number: number
  title: string
  url: string
  ciStatus: "passed" | "running" | "failed" | null
  statusLabel?: string
}

export function extractItemPr(params: {
  outs: readonly Out[]
  rel?: Rel | null
}): ItemPrSummary | null {
  for (const out of params.outs) {
    const [kind, rawTitle, location] = out
    const loc = location?.trim() ?? ""
    const urlMatch = loc.match(PR_URL_RE)
    if (kind !== "pr" && !urlMatch) continue
    const num = urlMatch ? Number(urlMatch[1]) : Number(rawTitle.match(/#(\d+)/)?.[1] ?? 0)
    const cleanTitle = rawTitle.replace(PR_TITLE_PREFIX_RE, "").trim() || rawTitle.trim()
    const outcome = params.rel?.outcome
    const ciStatus: ItemPrSummary["ciStatus"] =
      outcome === "released"
        ? "passed"
        : outcome === "releasing"
          ? "running"
          : outcome === "failed" || outcome === "not_released"
            ? "failed"
            : null
    return {
      number: Number.isFinite(num) ? num : 0,
      title: cleanTitle,
      url: loc,
      ciStatus,
      statusLabel: params.rel?.text,
    }
  }
  return null
}

export type RecentAction = {
  id: string
  kind: string
  verb: string
  target: string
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
      const verb = (e[2] || e[9] || "").trim()
      const target = (e[3] || e[10] || e[11] || "").trim()
      if (!verb && !target) continue
      const added = typeof e[6] === "number" ? e[6] : 0
      const removed = typeof e[7] === "number" ? e[7] : 0
      const delta = added > 0 || removed > 0 ? `+${added} \u2212${removed}` : null
      out.push({
        id: e[15] || `tool-${gIdx}-${eIdx}`,
        kind: e[1] || "other",
        verb: verb || e[1],
        target,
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
    const text = entry.text.trim()
    if (!text) continue
    fallback.push({
      id: String(entry.id ?? `tl-${i}`),
      kind: entry.kind,
      verb: entry.kind,
      target: text,
      delta: null,
      failed: entry.kind === "fail" || entry.kind === "error",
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
  meetingUrl?: string
  attendees?: number
  color: string
  startHm: string
  endHm: string
  topMin: number
  bottomMin: number
  col: number
  cols: number
  span: number
  status: "past" | "current" | "upcoming"
  awaitsReply: boolean
}

export type TodayDoneMarker = {
  key: string
  title: string
  hm: string
  minutes: number
  slotMinutes: number
  lane: number
  row: ChatTodoRow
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
  doneMarkers: TodayDoneMarker[]
  tomorrowEntries: TomorrowAgendaEntry[]
}

function hmToMinutes(hm: string): number {
  const [h, m] = hm.split(":").map(Number)
  return (Number.isFinite(h) ? h : 0) * 60 + (Number.isFinite(m) ? m : 0)
}

export function buildTodayTimelineModel(input: {
  events: readonly CalEvent[]
  todos: readonly Todo[]
  doneRows: readonly ChatTodoRow[]
  nowMs: number
  tz?: string | null
}): TodayTimelineModel {
  const tz = input.tz?.trim() || browserTz()
  const nowMs = input.nowMs
  const todayDay = dayIn(nowMs, tz)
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

  const timedEvents: TodayTimedBlock[] = placed.map((p, idx) => {
    const status: TodayTimedBlock["status"] =
      p.e.end_ms <= nowMs ? "past" : p.e.start_ms <= nowMs ? "current" : "upcoming"
    return {
      id: p.e.id,
      title: p.e.title || "",
      location: p.e.location,
      meetingUrl: p.e.meeting_url,
      attendees: p.e.attendees,
      color: colorOf(p.e.calendar.color, idx),
      startHm: hmIn(p.e.start_ms, tz),
      endHm: hmIn(p.e.end_ms, tz),
      topMin: Math.max(startMin, p.top),
      bottomMin: Math.min(endMin, Math.max(p.bottom, p.top + 22)),
      col: p.col,
      cols: p.cols,
      span: p.span,
      status,
      awaitsReply: p.e.my_rsvp === "needs_action",
    }
  })

  const rawDone = input.doneRows
    .map((row) => {
      const at = row.time.kind === "hm" ? row.time.at : row.sortAt
      if (!at || dayIn(at, tz) !== todayDay) return null
      const hm = hmIn(at, tz)
      const minutes = hmToMinutes(hm)
      return { row, hm, minutes }
    })
    .filter((x): x is NonNullable<typeof x> => x !== null)
    .sort((a, b) => a.minutes - b.minutes || a.row.key.localeCompare(b.row.key))

  const lastSlotByLane: [number, number] = [-Infinity, -Infinity]
  const doneMarkers: TodayDoneMarker[] = rawDone.map(({ row, hm, minutes }) => {
    const baseMin = Math.max(startMin + 4, Math.min(endMin - DONE_MARKER_GAP_MIN, minutes))
    let lane = 0
    if (baseMin - lastSlotByLane[0] < DONE_MARKER_GAP_MIN) {
      lane = baseMin - lastSlotByLane[1] >= DONE_MARKER_GAP_MIN ? 1 : 0
    }
    const slotMinutes = Math.min(
      endMin - DONE_MARKER_GAP_MIN,
      Math.max(baseMin, lastSlotByLane[lane] + DONE_MARKER_GAP_MIN),
    )
    lastSlotByLane[lane] = slotMinutes
    return {
      key: row.key,
      title: row.title,
      hm,
      minutes,
      slotMinutes,
      lane,
      row,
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
    doneMarkers,
    tomorrowEntries: [...tomorrowMeetings, ...tomorrowTodos],
  }
}
