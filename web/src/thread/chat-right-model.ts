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
  safeUrl,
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
/** Fixed rendered height (px) of a single done/cluster pill on the Today timeline. */
export const DONE_MARKER_HEIGHT_PX = 24
/** Minimum clear vertical gap (px) preserved between any two consecutive Today markers/clusters. */
export const DONE_MARKER_VERTICAL_GAP_PX = 4
export const TIMELINE_PX_PER_MIN = TIMELINE_HOUR_HEIGHT_PX / 60
/**
 * Minimum minute separation needed so two 24 px pills stay at least 4 px apart vertically
 * on a 40 px/hr grid: ceil((24 + 4) / (40 / 60)) = 42 min.
 * Markers closer than this are collapsed into a clickable cluster popover rather than split
 * into side-by-side lanes, because 3–5+ items in one hour or near the evening edge cannot
 * remain readable side-by-side inside a 360–454 px right rail.
 */
export const DONE_MARKER_MIN_GAP_MIN = Math.ceil(
  (DONE_MARKER_HEIGHT_PX + DONE_MARKER_VERTICAL_GAP_PX) / TIMELINE_PX_PER_MIN,
)
/** Minimum visual height (px) of a timed calendar event block (~33 min on a 40 px/hr grid). */
export const TIMELINE_EVENT_MIN_HEIGHT_PX = 22
/** Threshold height (px) below which timed calendar events switch to compact inline layout. */
export const TIMELINE_EVENT_COMPACT_HEIGHT_PX = 36
/** Vertical pixel clearance required between a done/report marker pill and a timed meeting block. */
export const TIMELINE_EVENT_MARKER_CLEARANCE_PX = 2
/** Percentage of the timeline track width allocated to meetings when sharing a row with a marker. */
export const TIMELINE_EVENT_SHARE_WITH_MARKER_PCT = 50
/** Fixed width (px) of a compact icon+time marker chip beside multi-column (cols >= 2) meetings. */
export const TIMELINE_COMPACT_MARKER_WIDTH_PX = 72
/** Horizontal pixel gap between shared meeting column and beside-meeting marker pill. */
export const TIMELINE_MARKER_BESIDE_EVENT_GAP_PX = 4

export type TimelineEventMarkerReserve = "none" | "half" | "compact"
export type TimelineMarkerLayout = "full" | "half" | "compact"
/** Edge padding (in minutes) so markers anchored near start/end of day stay inside the grid. */
export const DONE_MARKER_EDGE_PAD_MIN = Math.ceil(DONE_MARKER_HEIGHT_PX / 2 / TIMELINE_PX_PER_MIN)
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
  text: string
  author?: string
  created?: number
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
}): ItemOriginInfo | null {
  const originId = params.originMsgId?.trim()
  if (!originId) return null
  const match = params.messages.find((m) => m.id === originId)
  if (!match) return null
  const msgText = (match.t ?? "").trim()
  if (!msgText) return null
  return { text: msgText, author: match.k, created: match.created }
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
      const verb = (e[2] || e[9] || "").trim()
      const target = (e[3] || e[10] || e[11] || "").trim()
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
  meetingUrl?: string
  attendees?: number
  color: string
  startHm: string
  endHm: string
  topMin: number
  bottomMin: number
  topPx: number
  heightPx: number
  bottomPx: number
  besideMarker: boolean
  markerReserve: TimelineEventMarkerReserve
  col: number
  cols: number
  span: number
  status: "past" | "current" | "upcoming"
  awaitsReply: boolean
}

export type TodayDoneEntry = {
  key: string
  title: string
  hm: string
  minutes: number
  row: ChatTodoRow
}

export type TodayDoneMarker = {
  key: string
  slotMinutes: number
  topPx: number
  bottomPx: number
  hasEventNear: boolean
  layout: TimelineMarkerLayout
  firstHm: string
  lastHm: string
  entries: TodayDoneEntry[]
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
  totalDoneCount: number
  totalReportCount: number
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

  const rawEvents = placed.map((p, idx) => {
    const status: TodayTimedBlock["status"] =
      p.e.end_ms <= nowMs ? "past" : p.e.start_ms <= nowMs ? "current" : "upcoming"
    const topMin = Math.max(startMin, p.top)
    const bottomMin = Math.min(endMin, Math.max(p.bottom, p.top + 1))
    const topPx = (topMin - startMin) * TIMELINE_PX_PER_MIN
    const heightPx = Math.max(TIMELINE_EVENT_MIN_HEIGHT_PX, (bottomMin - topMin) * TIMELINE_PX_PER_MIN)
    const bottomPx = topPx + heightPx
    return {
      id: p.e.id,
      title: p.e.title || "",
      location: p.e.location,
      meetingUrl: p.e.meeting_url,
      attendees: p.e.attendees,
      color: colorOf(p.e.calendar.color, idx),
      startHm: hmIn(p.e.start_ms, tz),
      endHm: hmIn(p.e.end_ms, tz),
      topMin,
      bottomMin,
      topPx,
      heightPx,
      bottomPx,
      besideMarker: false,
      markerReserve: "none" as TimelineEventMarkerReserve,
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

  const minSlotMin = startMin + DONE_MARKER_EDGE_PAD_MIN
  const maxSlotMin = Math.max(minSlotMin, endMin - DONE_MARKER_EDGE_PAD_MIN)
  const gridHeightPx = (maxEndHour - minStartHour) * TIMELINE_HOUR_HEIGHT_PX
  const groups: { slotMinutes: number; firstHm: string; lastHm: string; entries: TodayDoneEntry[] }[] = []

  for (const { row, hm, minutes } of rawDone) {
    const entry: TodayDoneEntry = {
      key: row.key,
      title: row.title,
      hm,
      minutes,
      row,
    }
    const anchorMin = Math.max(minSlotMin, Math.min(maxSlotMin, minutes))
    const prev = groups[groups.length - 1]
    if (prev && anchorMin - prev.slotMinutes < DONE_MARKER_MIN_GAP_MIN) {
      prev.entries.push(entry)
      prev.lastHm = hm
      continue
    }
    groups.push({
      slotMinutes: anchorMin,
      firstHm: hm,
      lastHm: hm,
      entries: [entry],
    })
  }

  const doneMarkers: TodayDoneMarker[] = groups.map((g) => {
    const rawTop = ((g.slotMinutes - startMin) * TIMELINE_HOUR_HEIGHT_PX) / 60 - DONE_MARKER_HEIGHT_PX / 2
    const topPx = Math.max(0, Math.min(gridHeightPx - DONE_MARKER_HEIGHT_PX, rawTop))
    const bottomPx = topPx + DONE_MARKER_HEIGHT_PX
    const key = g.entries.length === 1 ? g.entries[0].key : `cluster:${g.entries[0].key}`
    const hasEventNear = rawEvents.some(
      (ev) =>
        bottomPx > ev.topPx - TIMELINE_EVENT_MARKER_CLEARANCE_PX &&
        topPx < ev.bottomPx + TIMELINE_EVENT_MARKER_CLEARANCE_PX,
    )
    return {
      key,
      slotMinutes: g.slotMinutes,
      topPx,
      bottomPx,
      hasEventNear,
      layout: hasEventNear ? ("half" as TimelineMarkerLayout) : ("full" as TimelineMarkerLayout),
      firstHm: g.firstHm,
      lastHm: g.lastHm,
      entries: g.entries,
    }
  })

  // Any timed event directly adjacent to a marker forces its entire visually overlapping event
  // component (`cols >= 2` sibling columns included) into the shared left track so sibling columns
  // neither overlap each other nor slide under the marker pill.
  const directlyNear = rawEvents.map((ev) =>
    doneMarkers.some(
      (m) =>
        m.bottomPx > ev.topPx - TIMELINE_EVENT_MARKER_CLEARANCE_PX &&
        m.topPx < ev.bottomPx + TIMELINE_EVENT_MARKER_CLEARANCE_PX,
    ),
  )
  const visited = new Array<boolean>(rawEvents.length).fill(false)
  for (let i = 0; i < rawEvents.length; i += 1) {
    if (visited[i]) continue
    const component: number[] = []
    const queue = [i]
    visited[i] = true
    let componentNear = false
    while (queue.length > 0) {
      const idx = queue.pop()!
      component.push(idx)
      if (directlyNear[idx]) componentNear = true
      const a = rawEvents[idx]
      for (let j = 0; j < rawEvents.length; j += 1) {
        if (visited[j]) continue
        const b = rawEvents[j]
        if (b.topPx < a.bottomPx && b.bottomPx > a.topPx) {
          visited[j] = true
          queue.push(j)
        }
      }
    }
    if (componentNear) {
      const hasMultiCol = component.some((idx) => rawEvents[idx].cols >= 2)
      const reserve: TimelineEventMarkerReserve = hasMultiCol ? "compact" : "half"
      for (const idx of component) {
        rawEvents[idx].besideMarker = true
        rawEvents[idx].markerReserve = reserve
      }
    }
  }
  const timedEvents: TodayTimedBlock[] = rawEvents
  for (const m of doneMarkers) {
    if (!m.hasEventNear) {
      m.layout = "full"
      continue
    }
    const usesCompact = timedEvents.some(
      (ev) =>
        ev.markerReserve === "compact" &&
        m.bottomPx > ev.topPx - TIMELINE_EVENT_MARKER_CLEARANCE_PX &&
        m.topPx < ev.bottomPx + TIMELINE_EVENT_MARKER_CLEARANCE_PX,
    )
    m.layout = usesCompact ? "compact" : "half"
  }
  const totalReportCount = rawDone.filter(({ row }) => Boolean(row.analysisReport)).length
  const totalDoneCount = rawDone.length - totalReportCount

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
    totalDoneCount,
    totalReportCount,
    tomorrowEntries: [...tomorrowMeetings, ...tomorrowTodos],
  }
}
