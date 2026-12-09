/* 日历's rules as plain functions without React, so node --test can check them: the shapes the Hub's calendar routes
 * answer with (steve-calendar `query.rs`), days and times in the reader's time zone, the range each view reads, how
 * events stack in a day, the month grid, and the day's summary, all by fixed rules.
 *
 * Time zone: the Hub resolves the reader's zone (their notification setting, else the workspace's) and answers with it
 * (`range.tz`); every day and clock time of the page is in that zone, not the browser's, so the page, the agents and
 * the reminders say the same times. Days are "YYYY-MM-DD" strings; their arithmetic is on the calendar, not on
 * milliseconds, so a daylight-saving change never moves a day. */

import { isOverdue, type Todo } from "../todos/model.ts"

/* ───────── what the Hub answers ───────── */
export type CalendarScope = "mine" | "subscribed" | "person" | "unassigned"
export type CalRange = { from: string; to: string; tz: string; from_ms: number; to_ms: number }
export type Organizer = { name: string | null; email: string | null; party_id: string | null; me: boolean }
/** one meeting as the agenda shows it: the occurrence in its main calendar, `also_in` the other calendars that have it */
export type CalEvent = {
  id: string; meeting_id: string | null
  calendar: { id: string; name: string; color?: string | null; scope?: CalendarScope }
  title: string | null; all_day: boolean; start_ms: number; end_ms: number
  /** local "YYYY-MM-DD HH:MM", or for an all-day event its first and last day (inclusive) */
  start: string; end: string | null
  status: "confirmed" | "tentative" | "cancelled" | string; busy_only: boolean; version: number
  location?: string; meeting_url?: string; excerpt?: string
  my_rsvp?: "accepted" | "declined" | "tentative" | "needs_action" | string
  organizer?: Organizer; also_in?: string[]; attendees?: number; conflicts_with?: string[]
}
export type CalStatus = {
  id: string; name: string; scope?: CalendarScope; color?: string | null
  state: "new" | "ok" | "error" | string; as_of: string | null; error: string | null
}
export type Agenda = { range: CalRange; events: CalEvent[]; calendars: CalStatus[] }
export type Attendee = { party_id: string | null; email: string | null; name: string | null; ext_ref: string | null; rsvp: string | null; organizer: boolean; optional: boolean; is_self: boolean }
/** one event read on its own: everyone in it, and how fresh its calendar is */
export type EventDetail = Omit<CalEvent, "attendees"> & { attendees: Attendee[]; deleted?: boolean; as_of?: string | null }
export type Slot = { start: string; end: string; start_ms: number; end_ms: number; why: string[] }
export type FreeTime = { range: CalRange; duration_min: number; slots: Slot[] }

/* ───────── days and times in a zone ───────── */
const fmts = new Map<string, Intl.DateTimeFormat>()
function fmt(tz: string) {
  let f = fmts.get(tz)
  if (!f) {
    try { f = new Intl.DateTimeFormat("en-US", { timeZone: tz, year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hourCycle: "h23" }) }
    catch { f = new Intl.DateTimeFormat("en-US", { timeZone: "UTC", year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hourCycle: "h23" }) }
    fmts.set(tz, f)
  }
  return f
}
/** a moment's local date and clock time in `tz` */
export function zoned(ms: number, tz: string) {
  const p: Record<string, string> = {}
  for (const x of fmt(tz).formatToParts(new Date(ms))) p[x.type] = x.value
  const hour = Number(p.hour) % 24
  return { day: `${p.year}-${p.month}-${p.day}`, hour, minute: Number(p.minute) }
}
const pad = (n: number) => String(n).padStart(2, "0")
/** the local day of a moment in `tz` */
export const dayIn = (ms: number, tz: string) => zoned(ms, tz).day
/** the local clock time of a moment in `tz`, "HH:MM" */
export const hmIn = (ms: number, tz: string) => { const z = zoned(ms, tz); return `${pad(z.hour)}:${pad(z.minute)}` }
/** two zones show the same date and clock time at `ms` (Asia/Taipei and Asia/Shanghai do) */
export const sameClock = (ms: number, a: string, b: string) => { const x = zoned(ms, a), y = zoned(ms, b); return x.day === y.day && x.hour === y.hour && x.minute === y.minute }
/** the browser's own zone */
export const browserTz = () => { try { return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC" } catch { return "UTC" } }
/** Resolve the effective IANA time zone shared by Chat left-rail "Done today" and right-rail "Today". */
export function resolveTodayTz(tz?: string | null): string {
  return tz?.trim() || browserTz()
}
/** Calendar day key ("YYYY-MM-DD") for `ms` in `tz` (falling back to the browser zone). */
export function todayKeyIn(ms: number, tz?: string | null): string {
  return dayIn(ms, resolveTodayTz(tz))
}
/** short GMT offset label for `tz` at `ms` (e.g., "GMT+8", "GMT-5"), derived purely from Hub-resolved `range.tz` */
export function tzOffsetLabel(tz: string, ms: number): string {
  try {
    const parts = new Intl.DateTimeFormat("en-US", { timeZone: tz, timeZoneName: "shortOffset" }).formatToParts(new Date(ms))
    return parts.find((p) => p.type === "timeZoneName")?.value ?? "GMT"
  } catch {
    return "GMT"
  }
}
/** GMT offset label for a viewed range (`days`): uses `now` when today is visible, else UTC noon of `days[0]`
 *  so browsing across DST boundaries displays the viewed range's actual offset instead of today's. */
export function tzOffsetForRange(days: string[], today: string, tz: string, now: number): string {
  const refMs = days.includes(today) ? now : (days[0] ? dateForName(days[0]).getTime() : now)
  return tzOffsetLabel(tz, refMs)
}

const utc = (day: string) => { const [y, m, d] = day.split("-").map(Number); return Date.UTC(y, m - 1, d) }
const ymd = (ms: number) => { const d = new Date(ms); return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}` }
/** the day `n` days after `day` */
export const plusDays = (day: string, n: number) => ymd(utc(day) + n * 86_400_000)
/** days from `a` to `b` */
export const daysBetween = (a: string, b: string) => Math.round((utc(b) - utc(a)) / 86_400_000)
/** Monday = 1 … Sunday = 7 */
export const isoWeekday = (day: string) => ((new Date(utc(day)).getUTCDay() + 6) % 7) + 1
/** the Monday of the week `day` is in */
export const mondayOf = (day: string) => plusDays(day, 1 - isoWeekday(day))
/** a day as a Date for formatting its name: noon UTC, so any display zone keeps the same date */
export const dateForName = (day: string) => new Date(utc(day) + 12 * 3_600_000)
export const isDay = (s: string | null | undefined): s is string => !!s && /^\d{4}-\d{2}-\d{2}$/.test(s) && ymd(utc(s)) === s

/** the six weeks (Monday first) of the month `day` is in, so the mini-month rail never changes height */
export function monthGrid(day: string): string[][] {
  const first = day.slice(0, 8) + "01", start = mondayOf(first)
  return Array.from({ length: 6 }, (_, w) => Array.from({ length: 7 }, (_, d) => plusDays(start, w * 7 + d)))
}
/** first day ("YYYY-MM-01") of `day`'s month */
export const firstOfMonth = (day: string) => day.slice(0, 8) + "01"
/** last day ("YYYY-MM-DD") of `day`'s month */
export function lastOfMonth(day: string): string {
  const [y, m] = day.split("-").map(Number)
  return ymd(Date.UTC(y, m, 0))
}
/** shift `day` by `delta` whole calendar months, clamping day-of-month to the target month's length */
export function plusMonths(day: string, delta: number): string {
  const [y, m, d] = day.split("-").map(Number)
  const total = y * 12 + (m - 1) + delta
  const ny = Math.floor(total / 12), nm = ((total % 12) + 12) % 12
  const maxDay = new Date(Date.UTC(ny, nm + 1, 0)).getUTCDate()
  return `${ny}-${pad(nm + 1)}-${pad(Math.min(d, maxDay))}`
}
/** Monday–Sunday weeks covering `day`'s calendar month (4, 5, or 6 rows) */
export function monthWeeks(day: string): string[][] {
  const start = mondayOf(firstOfMonth(day))
  const end = plusDays(mondayOf(lastOfMonth(day)), 6)
  const count = Math.round((daysBetween(start, end) + 1) / 7)
  return Array.from({ length: count }, (_, w) => Array.from({ length: 7 }, (_, d) => plusDays(start, w * 7 + d)))
}
/** ISO-8601 week number (1..53) for a local "YYYY-MM-DD" day */
export function isoWeekNumber(day: string): number {
  const thu = plusDays(day, 4 - isoWeekday(day))
  return Math.floor(daysBetween(thu.slice(0, 4) + "-01-01", thu) / 7) + 1
}

/* ───────── views and what each reads ───────── */
export type View = "day" | "week" | "three" | "month" | "agenda"
/** how many days the agenda lists from the day it starts on */
export const AGENDA_DAYS = 14
/** the days a view shows around `day` */
export function daysOf(view: View, day: string): string[] {
  if (view === "month") return monthWeeks(day).flat()
  const n = view === "day" ? 1 : view === "three" ? 3 : view === "agenda" ? AGENDA_DAYS : 7
  const start = view === "week" ? mondayOf(day) : day
  return Array.from({ length: n }, (_, i) => plusDays(start, i))
}
/** the day the 上一页 / 下一页 buttons go to */
export const step = (view: View, day: string, dir: 1 | -1) =>
  view === "month"
    ? plusMonths(firstOfMonth(day), dir)
    : plusDays(view === "week" ? mondayOf(day) : day, dir * (view === "day" ? 1 : view === "three" ? 3 : 7))
/** the query of the events route for a view: whole local days, `to` a date meaning the end of that day */
export function rangeOf(view: View, day: string) { const ds = daysOf(view, day); return { from: ds[0], to: ds[ds.length - 1] } }

/** the days an event is on: an all-day one its dates, a timed one each day it touches */
export function eventDays(e: CalEvent, tz: string): [string, string] {
  if (e.all_day) return [e.start.slice(0, 10), (e.end ?? e.start).slice(0, 10)]
  const a = dayIn(e.start_ms, tz), b = dayIn(Math.max(e.start_ms, e.end_ms - 1), tz)
  return [a, b]
}
export const onDay = (e: CalEvent, day: string, tz: string) => { const [a, b] = eventDays(e, tz); return a <= day && day <= b }

/** whether an event belongs to a calendar the viewer manages (not a read-only subscribed overlay) */
export const isPersonalCalendar = (e: Pick<CalEvent, "calendar">) => e.calendar.scope !== "subscribed"
/** an invitation you have not answered yet (personal calendars only) */
export const awaitsReply = (e: Pick<CalEvent, "calendar" | "my_rsvp" | "status">) =>
  isPersonalCalendar(e) && e.my_rsvp === "needs_action" && e.status !== "cancelled"
/** you said no: drawn faded, never busy, never the next meeting */
export const declined = (e: Pick<CalEvent, "my_rsvp">) => e.my_rsvp === "declined"
/** what the page calls a personal meeting: managed calendar, timed, not cancelled, not declined */
export const isMeeting = (e: CalEvent) =>
  isPersonalCalendar(e) && !e.all_day && e.status !== "cancelled" && !declined(e)

/* ───────── a day's timeline ───────── */
/** full 24-hour grid span rendered inside the scrollable timeline viewport */
export const FULL_DAY_HOURS = 24
/** default working-hours start to scroll the 24-hour timeline to */
export const DEFAULT_SCROLL_HOUR = 8
/** top breathing room above the first visible hour when auto-scrolling (minutes) */
export const SCROLL_LEAD_MIN = 30
/** the shortest block drawn, in minutes, so a 5-minute event still has room for its title */
export const MIN_BLOCK_MIN = 22
/** timed events spanning at least one full day render in the top banner instead of crowding the time grid */
export const BANNER_DURATION_MS = 24 * 3_600_000
/** whether an event renders in the spanning top banner (all-day or >= 24h multi-day timed event) */
export const isBannerEvent = (e: Pick<CalEvent, "all_day" | "start_ms" | "end_ms">) =>
  e.all_day || e.end_ms - e.start_ms >= BANNER_DURATION_MS

export type SpanBar = {
  e: CalEvent
  /** 0-based start column inside `days` */
  startCol: number
  /** number of day columns spanned inside `days` (>= 1) */
  span: number
  /** 0-based vertical track row */
  row: number
  /** event starts before `days[0]` */
  cutStart: boolean
  /** event continues past `days[days.length - 1]` */
  cutEnd: boolean
}
export type SpanLayout = {
  bars: SpanBar[]
  /** total tracks allocated across `days` */
  rows: number
  /** number of banner events touching each day column */
  perCol: number[]
}

export type IndexedBanner = { e: CalEvent; start: string; end: string }
export type DayEventIndex = {
  banners: IndexedBanner[]
  bannersByDay: Map<string, CalEvent[]>
  timedByDay: Map<string, CalEvent[]>
}

/** Single-pass day bucketing for non-cancelled events overlapping `[firstDay, lastDay]`.
 *  Calls `eventDays` (and thus `Intl.DateTimeFormat`) at most once per event instead of once per day column. */
export function indexEventsByDay(events: CalEvent[], firstDay: string, lastDay: string, tz: string): DayEventIndex {
  const banners: IndexedBanner[] = []
  const bannersByDay = new Map<string, CalEvent[]>()
  const timedByDay = new Map<string, CalEvent[]>()
  if (!firstDay || !lastDay || lastDay < firstDay) return { banners, bannersByDay, timedByDay }
  for (const e of events) {
    if (e.status === "cancelled") continue
    const [rawStart, rawEnd] = eventDays(e, tz)
    const evStart = rawStart, evEnd = rawEnd < rawStart ? rawStart : rawEnd
    if (evEnd < firstDay || evStart > lastDay) continue
    const from = evStart < firstDay ? firstDay : evStart
    const to = evEnd > lastDay ? lastDay : evEnd
    const target = isBannerEvent(e) ? bannersByDay : timedByDay
    if (target === bannersByDay) banners.push({ e, start: evStart, end: evEnd })
    for (let d = from; d <= to; d = plusDays(d, 1)) {
      let bucket = target.get(d)
      if (!bucket) { bucket = []; target.set(d, bucket) }
      bucket.push(e)
    }
  }
  return { banners, bannersByDay, timedByDay }
}

/** Single-pass day bucketing for open goal/todo marks within `[firstDay, lastDay]`. */
export function indexMarksByDay(todos: Todo[], firstDay: string, lastDay: string, tz: string, now: number): Map<string, DayMark[]> {
  const byDay = new Map<string, DayMark[]>()
  if (!firstDay || !lastDay || lastDay < firstDay) return byDay
  for (const t of todos) {
    if (t.state !== "open" || t.assignee === "steve") continue
    let day: string | null
    let mark: DayMark
    if (t.kind === "goal") {
      day = t.target_date
      mark = { kind: "goal", todo: t }
    } else {
      day = todoDay(t, tz)
      mark = { kind: "todo", todo: t, overdue: isOverdue(t, now) }
    }
    if (!day || day < firstDay || day > lastDay) continue
    let bucket = byDay.get(day)
    if (!bucket) { bucket = []; byDay.set(day, bucket) }
    bucket.push(mark)
  }
  for (const bucket of byDay.values()) {
    bucket.sort((a, b) => (a.kind === b.kind ? 0 : a.kind === "goal" ? -1 : 1) || Number(b.todo.star) - Number(a.todo.star) || (a.todo.due ?? 0) - (b.todo.due ?? 0))
  }
  return byDay
}

function layoutSpanIndexed(banners: IndexedBanner[], days: string[]): SpanLayout {
  const n = days.length
  const perCol = Array<number>(n).fill(0)
  if (!n) return { bars: [], rows: 0, perCol }
  const first = days[0], last = days[n - 1]
  const index = new Map(days.map((d, i) => [d, i]))
  const items: Omit<SpanBar, "row">[] = []
  for (const { e, start: evStart, end: evEnd } of banners) {
    if (evEnd < first || evStart > last) continue
    const cutStart = evStart < first
    const cutEnd = evEnd > last
    const startCol = cutStart ? 0 : (index.get(evStart) ?? 0)
    const endCol = cutEnd ? n - 1 : (index.get(evEnd) ?? n - 1)
    if (endCol < startCol) continue
    items.push({ e, startCol, span: endCol - startCol + 1, cutStart, cutEnd })
  }
  items.sort((a, b) =>
    a.startCol - b.startCol ||
    b.span - a.span ||
    Number(b.e.all_day) - Number(a.e.all_day) ||
    a.e.start_ms - b.e.start_ms ||
    a.e.id.localeCompare(b.e.id),
  )
  const trackEnds: number[] = []
  const bars: SpanBar[] = []
  for (const item of items) {
    let row = trackEnds.findIndex((end) => end <= item.startCol)
    const end = item.startCol + item.span
    if (row < 0) {
      row = trackEnds.length
      trackEnds.push(end)
    } else {
      trackEnds[row] = end
    }
    for (let c = item.startCol; c < end; c++) perCol[c]++
    bars.push({ ...item, row })
  }
  return { bars, rows: trackEnds.length, perCol }
}

/** Packs all-day and >= 24h multi-day events across `days` into non-overlapping horizontal tracks.
 *  Shared by the day/3-day/week top banner and month view week rows. */
export function layoutSpan(events: CalEvent[], days: string[], tz: string): SpanLayout {
  if (!days.length) return { bars: [], rows: 0, perCol: [] }
  const banners: IndexedBanner[] = []
  for (const e of events) {
    if (e.status === "cancelled" || !isBannerEvent(e)) continue
    const [rawStart, rawEnd] = eventDays(e, tz)
    banners.push({ e, start: rawStart, end: rawEnd < rawStart ? rawStart : rawEnd })
  }
  return layoutSpanIndexed(banners, days)
}

/** maximum inline rows (spanning tracks + single-day timed events/marks) shown per day cell in month view */
export const MONTH_CELL_MAX_ROWS = 4

export type MonthDayItem =
  | { kind: "event"; e: CalEvent }
  | { kind: "mark"; mark: DayMark }

export type MonthDayCell = {
  day: string
  /** 0-based grid row where single-day items start (strictly below every visible spanning bar covering this column) */
  startRow: number
  /** inline single-day timed events and todo/goal marks */
  shown: MonthDayItem[]
  /** all non-cancelled events on this day (banner first, then timed by start_ms) for the overflow popover */
  allEvents: CalEvent[]
  /** all open goal/todo marks on this day for the overflow popover */
  allMarks: DayMark[]
  /** count of hidden items in this column (overflowing spanning bars + overflowing timed events/marks) */
  hidden: number
}

export type MonthWeekLayout = {
  days: string[]
  weekNumber: number
  /** spanning bars drawn inline across the week (row < maxRows) */
  bars: SpanBar[]
  /** highest inline content row used across the week (0..maxRows) */
  contentRows: number
  /** true when any column in this week overflows and shows a "+N more" button */
  hasMore: boolean
  cells: MonthDayCell[]
}

const byStartThenId = (a: CalEvent, b: CalEvent) => a.start_ms - b.start_ms || a.id.localeCompare(b.id)

function buildMonthWeek(
  weekDays: string[],
  indexed: DayEventIndex,
  marksByDay: Map<string, DayMark[]>,
  maxRows: number,
): MonthWeekLayout {
  const span = layoutSpanIndexed(indexed.banners, weekDays)
  const bars = span.bars.filter((b) => b.row < maxRows)
  let contentRows = bars.reduce((m, b) => Math.max(m, b.row + 1), 0)
  let hasMore = false

  const cells: MonthDayCell[] = weekDays.map((day, col) => {
    let startRow = 0
    let hiddenBars = 0
    for (const b of span.bars) {
      if (b.startCol <= col && col < b.startCol + b.span) {
        if (b.row < maxRows) startRow = Math.max(startRow, b.row + 1)
        else hiddenBars++
      }
    }
    const dayBanners = indexed.bannersByDay.get(day)?.slice().sort(byStartThenId) ?? []
    const timed = indexed.timedByDay.get(day)?.slice().sort(byStartThenId) ?? []
    const allEvents = dayBanners.length ? [...dayBanners, ...timed] : timed
    const allMarks = marksByDay.get(day) ?? []
    const singleItems: MonthDayItem[] = [
      ...timed.map((e): MonthDayItem => ({ kind: "event", e })),
      ...allMarks.map((mark): MonthDayItem => ({ kind: "mark", mark })),
    ]
    const budget = Math.max(0, maxRows - startRow)
    const shown = singleItems.slice(0, budget)
    const hidden = hiddenBars + Math.max(0, singleItems.length - shown.length)
    contentRows = Math.max(contentRows, startRow + shown.length)
    if (hidden > 0) hasMore = true
    return { day, startRow, shown, allEvents, allMarks, hidden }
  })

  return {
    days: weekDays,
    weekNumber: weekDays.length ? isoWeekNumber(weekDays[0]) : 1,
    bars,
    contentRows,
    hasMore,
    cells,
  }
}

/** Packs one week row of Month view using `layoutSpan` for multi-day/all-day bars plus single-day timed rows & marks. */
export function layoutMonthWeek(
  events: CalEvent[],
  todos: Todo[],
  weekDays: string[],
  tz: string,
  now: number,
  maxRows = MONTH_CELL_MAX_ROWS,
): MonthWeekLayout {
  const firstDay = weekDays[0] ?? "", lastDay = weekDays[weekDays.length - 1] ?? ""
  const indexed = indexEventsByDay(events, firstDay, lastDay, tz)
  const marksByDay = indexMarksByDay(todos, firstDay, lastDay, tz, now)
  return buildMonthWeek(weekDays, indexed, marksByDay, maxRows)
}

/** Packs every week row of `day`'s calendar month with a single O(E + T) pass over events and todos. */
export function layoutMonth(
  events: CalEvent[],
  todos: Todo[],
  day: string,
  tz: string,
  now: number,
  maxRows = MONTH_CELL_MAX_ROWS,
): MonthWeekLayout[] {
  const weeks = monthWeeks(day)
  const firstDay = weeks[0]?.[0] ?? ""
  const lastWeek = weeks[weeks.length - 1]
  const lastDay = lastWeek?.[lastWeek.length - 1] ?? ""
  const indexed = indexEventsByDay(events, firstDay, lastDay, tz)
  const marksByDay = indexMarksByDay(todos, firstDay, lastDay, tz, now)
  return weeks.map((w) => buildMonthWeek(w, indexed, marksByDay, maxRows))
}

export type Placed = { e: CalEvent; top: number; bottom: number; col: number; cols: number; span: number; cutStart: boolean; cutEnd: boolean }
/** where a timed event sits on `day`, in minutes after local midnight (end exclusive), clipped to the day */
export function minutesOn(e: CalEvent, day: string, tz: string): [number, number, boolean, boolean] {
  const s = zoned(e.start_ms, tz), last = zoned(Math.max(e.start_ms, e.end_ms - 1), tz)
  const cutStart = s.day < day, cutEnd = last.day > day
  const a = cutStart ? 0 : s.hour * 60 + s.minute
  const b = cutEnd ? 24 * 60 : e.end_ms <= e.start_ms ? a : last.hour * 60 + last.minute + 1
  return [a, Math.max(b, a), cutStart, cutEnd]
}
function layoutDayTimed(dayEvents: CalEvent[], day: string, tz: string): Placed[] {
  const xs = dayEvents.map((e) => {
    const [top, bottom, cutStart, cutEnd] = minutesOn(e, day, tz)
    return { e, top, bottom: Math.max(bottom, top + MIN_BLOCK_MIN), col: 0, cols: 1, span: 1, cutStart, cutEnd }
  }).sort((x, y) => x.top - y.top || y.bottom - x.bottom || x.e.id.localeCompare(y.e.id))
  let group: Placed[] = [], ends: number[] = [], byCol: Placed[][] = [], groupEnd = -1
  const close = () => {
    const cols = ends.length
    for (const p of group) {
      p.cols = cols
      let span = 1
      while (p.col + span < cols) {
        const colItems = byCol[p.col + span]
        const blocked = colItems.some((o) => o.top < p.bottom && o.bottom > p.top)
        if (blocked) break
        span++
      }
      p.span = span
    }
    group = []; ends = []; byCol = []
  }
  for (const p of xs) {
    if (p.top >= groupEnd) { close(); groupEnd = -1 }
    let col = ends.findIndex((end) => end <= p.top)
    if (col < 0) { col = ends.length; ends.push(p.bottom); byCol.push([p]) }
    else { ends[col] = p.bottom; byCol[col].push(p) }
    p.col = col; group.push(p); groupEnd = Math.max(groupEnd, p.bottom)
  }
  close()
  return xs
}
/** the timed events of `day` side by side: overlapping events share columns, each takes the first free column,
 *  a cluster keeps one column count, and blocks expand rightward into any adjacent columns free during their interval */
export function layoutDay(events: CalEvent[], day: string, tz: string): Placed[] {
  return layoutDayTimed(events.filter((e) => !isBannerEvent(e) && e.status !== "cancelled" && onDay(e, day, tz)), day, tz)
}
/** Single-pass layout for a multi-day `TimeGrid` (1, 3, or 7 days): buckets events and todos once across the range. */
export function layoutTimeGrid(
  events: CalEvent[],
  todos: Todo[],
  days: string[],
  tz: string,
  now: number,
): { placed: Placed[][]; span: SpanLayout; marks: DayMark[][] } {
  const firstDay = days[0] ?? "", lastDay = days[days.length - 1] ?? ""
  const indexed = indexEventsByDay(events, firstDay, lastDay, tz)
  const marksByDay = indexMarksByDay(todos, firstDay, lastDay, tz, now)
  const placed = days.map((d) => layoutDayTimed(indexed.timedByDay.get(d) ?? [], d, tz))
  const span = layoutSpanIndexed(indexed.banners, days)
  const marks = days.map((d) => marksByDay.get(d) ?? [])
  return { placed, span, marks }
}
/** Initial scroll offset (in minutes from midnight) for the 24-hour timeline: 07:30 by default,
 *  or 30 minutes before the earliest event's whole hour when an event starts before 08:00. */
export function initialScrollMinutes(placed: Placed[][]): number {
  let earliest = DEFAULT_SCROLL_HOUR * 60
  for (const p of placed.flat()) {
    if (p.top < earliest) earliest = Math.floor(p.top / 60) * 60
  }
  return Math.max(0, earliest - SCROLL_LEAD_MIN)
}

/* ───────── deadlines on the calendar ───────── */
/** the local day of a todo's deadline in the calendar's zone: a day-only one as written, one with a time in `tz` */
export const todoDay = (t: Pick<Todo, "due" | "due_date">, tz: string) => t.due_date ?? (t.due != null ? dayIn(t.due, tz) : null)
export type DayMark = { kind: "todo"; todo: Todo; overdue: boolean } | { kind: "goal"; todo: Todo }
/** what the all-day row of `day` holds beside all-day events: open todos due that day, open goals whose target it is */
export function marksOn(todos: Todo[], day: string, tz: string, now: number): DayMark[] {
  const out: DayMark[] = []
  for (const t of todos) {
    if (t.state !== "open" || t.assignee === "steve") continue
    if (t.kind === "goal") { if (t.target_date === day) out.push({ kind: "goal", todo: t }); continue }
    if (todoDay(t, tz) === day) out.push({ kind: "todo", todo: t, overdue: isOverdue(t, now) })
  }
  return out.sort((a, b) => (a.kind === b.kind ? 0 : a.kind === "goal" ? -1 : 1) || Number(b.todo.star) - Number(a.todo.star) || (a.todo.due ?? 0) - (b.todo.due ?? 0))
}

/* ───────── the day's summary (rules, no model) ───────── */
/** how long a free time the day's summary looks for */
export const FREE_MIN = 30
export type DaySummary = {
  meetings: number; conflicts: CalEvent[]; invites: CalEvent[]
  dueToday: Todo[]; overdue: Todo[]; goals: Todo[]
  /** nothing on: no meeting, nothing due or overdue */
  quiet: boolean
}
export function summarize(events: CalEvent[], todos: Todo[], day: string, tz: string, now: number): DaySummary {
  const today = events.filter((e) => onDay(e, day, tz))
  const meetings = today.filter(isMeeting)
  const conflicts = meetings.filter((e) => e.conflicts_with?.length)
  const invites = today.filter(awaitsReply)
  const open = todos.filter((t) => t.assignee !== "steve" && t.state === "open" && t.kind === "todo" && !(t.snooze_until != null && t.snooze_until > now))
  const dueToday = open.filter((t) => todoDay(t, tz) === day && !isOverdue(t, now))
  const overdue = open.filter((t) => isOverdue(t, now))
  const weekEnd = plusDays(mondayOf(day), 6)
  const goals = todos.filter((t) => t.assignee !== "steve" && t.kind === "goal" && t.state === "open" && t.target_date != null && t.target_date >= day && t.target_date <= weekEnd)
  return { meetings: meetings.length, conflicts, invites, dueToday, overdue, goals, quiet: !meetings.length && !invites.length && !dueToday.length && !overdue.length }
}
/** the meeting on now or next on `day`: one you have not declined, not cancelled, not over */
export function nextMeeting(events: CalEvent[], now: number): CalEvent | null {
  return events.filter((e) => isMeeting(e) && e.end_ms > now).sort((a, b) => a.start_ms - b.start_ms)[0] ?? null
}

/* ───────── the agenda ───────── */
/** the agenda's days with what is on each, empty days left out: all-day events first, then by start */
export function agendaDays(events: CalEvent[], days: string[], tz: string): [string, CalEvent[]][] {
  return days.map((d) => [d, events.filter((e) => e.status !== "cancelled" && onDay(e, d, tz)).sort((a, b) => Number(isBannerEvent(b)) - Number(isBannerEvent(a)) || a.start_ms - b.start_ms)] as [string, CalEvent[]])
    .filter(([, xs]) => xs.length > 0)
}

/* ───────── calendars ───────── */
/** a calendar's colour: the source's own, else the n-th of the series colours */
export const SERIES = 5
export const colorOf = (color: string | null | undefined, n: number) => (color && /^#[0-9a-f]{3,8}$/i.test(color) ? color : `var(--series-${(n % SERIES) + 1})`)

/** curated quiet palette for custom calendar colors across light and dark themes */
export const CALENDAR_PALETTE = [
  "#3b82f6",
  "#10b981",
  "#f59e0b",
  "#ef4444",
  "#8b5cf6",
  "#ec4899",
  "#06b6d4",
  "#f97316",
  "#6366f1",
  "#64748b",
] as const

export type CalendarGroupEntry<T> = { c: { id: string; scope: CalendarScope; party_id: string | null; party_name: string | null }; item: T }
/** partitions calendars into managed (mine), subscribed, per-contact free/busy, and unassigned free/busy */
export function groupCalendars<T extends { c: { id: string; scope: CalendarScope; party_id: string | null; party_name: string | null } }>(all: T[]) {
  const managed: T[] = []
  const subscribed: T[] = []
  const others = new Map<string, T[]>()
  const unassigned: T[] = []
  for (const x of all) {
    if (x.c.scope === "mine") managed.push(x)
    else if (x.c.scope === "subscribed") subscribed.push(x)
    else if (x.c.scope === "person") {
      const label = x.c.party_name ?? x.c.party_id ?? ""
      others.set(label, [...(others.get(label) ?? []), x])
    } else unassigned.push(x)
  }
  return { managed, subscribed, others, unassigned }
}

export type CalSourceStateLike = {
  status: string
  read_only?: boolean
  last_synced_at?: number | null
  calendars?: ReadonlyArray<{ synced_at: number | null; gone?: boolean }>
}

/** Structured check: whether a calendar source's connection is paused (never guesses from prose). */
export function isSourcePaused(source: Pick<CalSourceStateLike, "status">): boolean {
  return source.status === "paused"
}

/** Structured check: whether a calendar source is read-only (paused or explicitly marked read_only). */
export function isSourceReadOnly(source: Pick<CalSourceStateLike, "status" | "read_only">): boolean {
  return source.read_only === true || source.status === "paused"
}

export type CalSourceErrorCountLike = {
  status: string
  calendars?: ReadonlyArray<{ enabled: boolean; gone?: boolean; scope: string; sync_state: string }>
}

/** Counts visible managed/subscribed calendars in error state across live (non-paused) sources only. */
export function countLiveFailedCalendars(sources: ReadonlyArray<CalSourceErrorCountLike>): number {
  let n = 0
  for (const s of sources) {
    if (isSourcePaused(s)) continue
    for (const c of s.calendars ?? []) {
      if (c.enabled && !c.gone && (c.scope === "mine" || c.scope === "subscribed") && c.sync_state === "error") n++
    }
  }
  return n
}

/** Latest known sync timestamp (Unix ms) across the given sources, or null if none have synced. */
export function lastSyncedAtOf(sources: ReadonlyArray<CalSourceStateLike>): number | null {
  let latest: number | null = null
  for (const s of sources) {
    if (typeof s.last_synced_at === "number" && (latest === null || s.last_synced_at > latest)) {
      latest = s.last_synced_at
    }
    for (const c of s.calendars ?? []) {
      if (c.gone) continue
      if (typeof c.synced_at === "number" && (latest === null || c.synced_at > latest)) {
        latest = c.synced_at
      }
    }
  }
  return latest
}

/** a meeting link the page may open: http(s) only, never a script or a file */
export const safeUrl = (u: string | null | undefined) => (u && /^https?:\/\/[^\s]+$/i.test(u.trim()) ? u.trim() : null)
