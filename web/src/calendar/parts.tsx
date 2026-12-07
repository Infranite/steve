/* 日历's building blocks: the timeline of one or more days (day, 3 日, week) with its all-day row, the agenda list, the
 * week strip of a phone, the month grid and the sources list of the week view's rail. affectUI has no calendar grid or
 * week view, so these are Steve's own, drawn with its tokens: each calendar in its colour (the source's, else a series
 * colour), an invitation you have not answered dashed, a conflict with a red edge, a declined meeting faded, the
 * current time as a red line. */
import { useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from "react"
import { ChevronDownIcon, ChevronLeftIcon, ChevronRightIcon, FlagIcon, MapPinIcon, SquareIcon } from "lucide-react"
import { cn } from "cn"
import { Checkbox } from "@/components/ui/checkbox"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover"
import { useT } from "@/i18n"
import { ago } from "@/i18n/format"
import type { CalSource } from "@/api/calendar"
import { isOverdue, type Todo } from "@/todos/model"
import { CalendarColorPicker } from "./color-picker"
import { dayLabel, daysLabel, dayLong, monthLabel, weekdayLabel, weekdayNarrow } from "./format"
import {
  awaitsReply, dayIn, declined, eventDays, FULL_DAY_HOURS, groupCalendars, hmIn, initialScrollMinutes, isBannerEvent, isoWeekNumber, isSourcePaused, isSourceReadOnly, layoutMonth, layoutTimeGrid, marksOn, monthGrid, onDay, plusDays, tzOffsetForRange, zoned,
  type CalEvent, type DayMark, type MonthDayCell, type Placed, type SpanBar,
} from "./model"

/** where the page is and how to get elsewhere: the links of a day, a view, an event */
export type Nav = { day: (d: string) => string; event: (id: string) => string; selected?: string }
/** the colour of each calendar by id */
export type Colors = Map<string, string>
const colorFor = (colors: Colors, e: Pick<CalEvent, "calendar">) =>
  colors.get(e.calendar.id) ?? (e.calendar.color && /^#[0-9a-f]{3,8}$/i.test(e.calendar.color) ? e.calendar.color : "var(--series-other)")

/** an event's title; a calendar that keeps busy times only has none */
export function useTitle() {
  const t = useT()
  return (e: Pick<CalEvent, "title" | "busy_only">) => e.busy_only && !e.title ? t("calendar:grid.busy") : e.title?.trim() || t("calendar:grid.untitled")
}
/** the time of an event in a line: 10:30–11:30, or 全天 */
export function useWhen() {
  const t = useT()
  return (e: CalEvent, tz: string) => e.all_day
    ? (e.end && e.end !== e.start ? t("calendar:grid.allDayRange", { range: daysLabel(e.start, e.end) }) : t("calendar:grid.allDay"))
    : `${hmIn(e.start_ms, tz)}–${hmIn(e.end_ms, tz)}`
}
/** a block's tint: the calendar's colour mixed into the card, stronger in dark mode through the token itself */
export const tint = (color: string, pct = 16): CSSProperties => ({ backgroundColor: `color-mix(in srgb, ${color} ${pct}%, var(--card))` })

/* ───────── the timeline ───────── */
/** an hour's height in the timeline (px) */
export const HOUR_PX = 52
/** how many items an all-day cell shows before "还有 N 项" */
export const ALL_DAY_SHOWN = 3
/** block height thresholds (px) controlling 1-line, 2-line, and 3-line (with room) layouts */
const BLOCK_COMPACT_PX = 30
const BLOCK_ROOM_ROW_PX = 50
/** minutes around the current time where integer hour labels fade so the live clock label never collides */
const NOW_LABEL_CLEARANCE_MIN = 16
/** localStorage key persisting sidebar calendar group collapse state across reloads and views */
const RAIL_GROUPS_KEY = "steve-cal-rail-groups"

function readRailGroups(): { managed: boolean; subscribed: boolean } {
  try {
    const raw = JSON.parse(localStorage.getItem(RAIL_GROUPS_KEY) ?? "{}") as Partial<{ managed: boolean; subscribed: boolean }>
    return { managed: raw.managed !== false, subscribed: raw.subscribed !== false }
  } catch {
    return { managed: true, subscribed: true }
  }
}

function writeRailGroups(next: { managed: boolean; subscribed: boolean }) {
  try { localStorage.setItem(RAIL_GROUPS_KEY, JSON.stringify(next)) } catch { /* private mode */ }
}

function inviteStyle(color: string): CSSProperties {
  return {
    borderColor: `color-mix(in srgb, ${color} 48%, transparent)`,
    backgroundImage: `repeating-linear-gradient(-45deg, transparent, transparent 5px, color-mix(in srgb, ${color} 6%, transparent) 5px, color-mix(in srgb, ${color} 6%, transparent) 10px)`,
  }
}

function Block({ p, color, nav, tz, narrow }: { p: Placed; color: string; nav: Nav; tz: string; narrow: boolean }) {
  const t = useT(), title = useTitle()
  const e = p.e, h = ((p.bottom - p.top) / 60) * HOUR_PX
  const invite = awaitsReply(e), clash = !!e.conflicts_with?.length, no = declined(e), subscribed = e.calendar.scope === "subscribed"
  const startClock = p.cutStart ? "…" : hmIn(e.start_ms, tz)
  const endClock = p.cutEnd ? "…" : hmIn(e.end_ms, tz)
  const timeRange = `${startClock}–${endClock}`
  const loc = e.location?.trim() || null
  const style: CSSProperties = {
    top: (p.top / 60) * HOUR_PX + 1,
    height: Math.max(h - 2, 16),
    left: `calc(${(p.col / p.cols) * 100}% + 2px)`,
    width: `calc(${(p.span / p.cols) * 100}% - 4px)`,
    ...(no
      ? { backgroundColor: "color-mix(in srgb, var(--muted) 55%, var(--card))", borderLeftColor: `color-mix(in srgb, ${color} 40%, transparent)` }
      : invite
        ? inviteStyle(color)
        : { ...tint(color, subscribed ? 10 : 14), borderLeftColor: color }),
  }
  const tip = `${title(e)} · ${hmIn(e.start_ms, tz)}–${hmIn(e.end_ms, tz)}${loc ? " · " + loc : ""} · ${e.calendar.name}${invite ? " · " + t("calendar:grid.invite") : ""}${clash ? " · " + t("calendar:grid.conflict") : ""}`
  return (
    <a href={nav.event(e.id)} style={style}
      className={cn(
        "absolute z-[1] flex min-w-0 overflow-hidden rounded-md px-1.5 text-left text-foreground outline-none transition-shadow duration-120 hover:shadow-[var(--lift-hover)] focus-visible:ring-2 focus-visible:ring-ring",
        h < BLOCK_COMPACT_PX ? "flex-row items-center gap-1" : "flex-col py-0.5",
        no ? "border-l-2 opacity-50" : invite ? "border border-dashed bg-card/85" : subscribed ? "border-l-2" : "border-l-[3px]",
        clash && "ring-1 ring-destructive/45",
        nav.selected === e.id && "ring-2 ring-primary",
      )}
      title={tip}
      data-cal-event={e.id} data-cal-scope={e.calendar.scope ?? "mine"} data-cal-invite={invite || undefined} data-cal-conflict={clash || undefined} data-cal-declined={no || undefined}>
      {clash && h >= BLOCK_COMPACT_PX && <span className="pointer-events-none absolute top-1 right-1 size-1.5 rounded-full bg-destructive" aria-hidden />}
      <span className={cn("truncate type-label font-medium", h < BLOCK_COMPACT_PX ? "min-w-0 flex-1 leading-none" : "leading-snug", clash && h >= BLOCK_COMPACT_PX && "pr-2.5", no && "line-through")}>{title(e)}</span>
      {h < BLOCK_COMPACT_PX && !narrow && (
        <span className="shrink-0 text-[11px] tabular-nums text-muted-foreground">{startClock}</span>
      )}
      {h < BLOCK_COMPACT_PX && clash && <span className="size-1.5 shrink-0 rounded-full bg-destructive" aria-hidden />}
      {h >= BLOCK_COMPACT_PX && h < BLOCK_ROOM_ROW_PX && !narrow && (
        <span className="truncate text-[11px] leading-tight text-muted-foreground tabular-nums">
          {timeRange}{loc ? ` · ${loc}` : invite ? ` · ${t("calendar:grid.invite")}` : ""}
        </span>
      )}
      {h >= BLOCK_ROOM_ROW_PX && !narrow && (
        <>
          <span className="truncate text-[11px] leading-tight text-muted-foreground tabular-nums">
            {timeRange}{invite ? ` · ${t("calendar:grid.invite")}` : ""}
          </span>
          {loc && (
            <span className="mt-0.5 flex min-w-0 items-center gap-0.5 text-[11px] leading-tight text-muted-foreground/90" data-cal-event-loc>
              <MapPinIcon className="size-2.5 shrink-0 opacity-70" aria-hidden />
              <span className="truncate">{loc}</span>
            </span>
          )}
        </>
      )}
    </a>
  )
}

/** tooltip range text for a banner event (all-day or >= 24h timed multi-day) */
function bannerRangeText(e: CalEvent, tz: string, when: (ev: CalEvent, zone: string) => string): string {
  if (e.all_day) return when(e, tz)
  const [d0, d1] = eventDays(e, tz)
  return d0 !== d1 ? `${daysLabel(d0, d1)} · ${hmIn(e.start_ms, tz)}–${hmIn(e.end_ms, tz)}` : when(e, tz)
}

/** one spanning bar in the top all-day strip or a month week row (all-day or >= 24h multi-day event) */
function SpanChip({ bar, colors, nav, tz, compact = false }: { bar: SpanBar; colors: Colors; nav: Nav; tz: string; compact?: boolean }) {
  const title = useTitle(), when = useWhen()
  const e = bar.e
  const c = colorFor(colors, e)
  const invite = awaitsReply(e), no = declined(e), subscribed = e.calendar.scope === "subscribed"
  const rangeText = bannerRangeText(e, tz, when)
  const style: CSSProperties = {
    gridColumn: `${bar.startCol + 1} / span ${bar.span}`,
    gridRow: bar.row + 1,
    ...(invite ? { borderColor: c } : { ...tint(c, subscribed ? 15 : 20), borderLeftColor: c }),
  }
  return (
    <a
      href={nav.event(e.id)}
      style={style}
      title={`${title(e)} · ${rangeText} · ${e.calendar.name}`}
      className={cn(
        "flex min-w-0 items-center gap-1 overflow-hidden px-1.5 text-foreground outline-none transition-shadow duration-120 hover:brightness-95 focus-visible:ring-2 focus-visible:ring-ring",
        compact ? "h-[21px] text-[12px] leading-none" : "h-6 type-label",
        bar.cutStart ? "ml-0 rounded-l-none" : "ml-1 rounded-l-[5px]",
        bar.cutEnd ? "mr-0 rounded-r-none" : "mr-1 rounded-r-[5px]",
        invite
          ? cn("border border-dashed bg-card/60", bar.cutStart && "border-l-0", bar.cutEnd && "border-r-0")
          : bar.cutStart
            ? "border-l-0"
            : subscribed
              ? "border-l-2"
              : "border-l-[3px]",
        no && "opacity-55",
        nav.selected === e.id && "ring-2 ring-primary",
      )}
      data-cal-allday={e.id}
      data-cal-span={bar.span}
      data-cal-span-row={bar.row}
      data-cal-cut-start={bar.cutStart || undefined}
      data-cal-cut-end={bar.cutEnd || undefined}
      data-cal-scope={e.calendar.scope ?? "mine"}
      data-cal-invite={invite || undefined}
      data-cal-declined={no || undefined}
    >
      {!e.all_day && !bar.cutStart && (
        <span className="shrink-0 tabular-nums text-muted-foreground">{hmIn(e.start_ms, tz)}</span>
      )}
      <span className={cn("truncate font-medium", no && "line-through")}>{title(e)}</span>
    </a>
  )
}

/** a single-day todo deadline or goal target mark inside the all-day strip, month grid, or agenda */
function MarkChip({ x, compact = false, style }: { x: DayMark; compact?: boolean; style?: CSSProperties }) {
  const t = useT()
  const base = compact ? "mx-1 h-[21px] py-0 text-[11px] leading-none" : "py-0.5 type-label"
  if (x.kind === "goal") return <a href={"#/todos/" + x.todo.id} style={style} className={cn("flex min-w-0 items-center gap-1 rounded-[5px] bg-primary/10 px-1.5 text-primary hover:bg-primary/15", base)} title={t("calendar:grid.goal", { text: x.todo.text })} data-cal-mark="goal">
    <FlagIcon className="size-3 shrink-0" aria-hidden /><span className="truncate">{x.todo.text}</span></a>
  return <a href={"#/todos/" + x.todo.id} style={style} className={cn("flex min-w-0 items-center gap-1 rounded-[5px] bg-muted px-1.5 hover:bg-accent", base, x.overdue ? "text-destructive" : "text-foreground/85")} title={t(x.overdue ? "calendar:grid.overdue" : "calendar:grid.due", { text: x.todo.text })} data-cal-mark="todo">
    <SquareIcon className="size-3 shrink-0" aria-hidden /><span className="truncate">{x.todo.text}</span></a>
}

/** The timeline of `days` side by side: sticky header with GMT offset + spanning all-day banner,
 *  then a scrollable 24-hour grid that auto-scrolls to working hours with a live current-time clock label. */
export function TimeGrid({
  days,
  events,
  todos,
  tz,
  now,
  nav,
  colors,
  ready = true,
}: {
  days: string[]
  events: CalEvent[]
  todos: Todo[]
  tz: string
  now: number
  nav: Nav
  colors: Colors
  ready?: boolean
}) {
  const t = useT()
  const scrollRef = useRef<HTMLDivElement>(null)
  const lastScrolledRef = useRef<string | null>(null)
  const today = dayIn(now, tz), z = zoned(now, tz), nowMin = z.hour * 60 + z.minute
  const showsToday = days.includes(today)
  const daysKey = days.join(",")
  const overdueTick = todos.reduce(
    (n, x) => (x.state === "open" && x.kind === "todo" && (x.due != null || x.due_date != null) && isOverdue(x, now) ? n + 1 : n),
    0,
  )
  const { placed, span, marks } = useMemo(
    () => layoutTimeGrid(events, todos, days, tz, now),
    // `today` + `overdueTick` capture every time-dependent transition (`isOverdue`) so clicks and quiet minute ticks hit cache.
    [events, todos, daysKey, tz, today, overdueTick], // eslint-disable-line react-hooks/exhaustive-deps
  )
  const hasAllDay = span.bars.length > 0 || marks.some((xs) => xs.length > 0)
  const narrow = days.length >= 3
  const cols: CSSProperties = { gridTemplateColumns: `3.25rem repeat(${days.length}, minmax(0, 1fr))` }
  const dayCols: CSSProperties = { gridTemplateColumns: `repeat(${days.length}, minmax(0, 1fr))` }
  const [more, setMore] = useState(false)

  const scrollKey = `${days[0] ?? ""}:${days.length}:${tz}`
  useLayoutEffect(() => {
    const el = scrollRef.current
    if (!el || !ready || lastScrolledRef.current === scrollKey) return
    el.scrollTop = (initialScrollMinutes(placed) / 60) * HOUR_PX
    lastScrolledRef.current = scrollKey
  }, [scrollKey, ready, placed])

  const visibleBars = more ? span.bars : span.bars.filter((b) => b.row < ALL_DAY_SHOWN)
  const colHiddenBars = days.map((_, i) =>
    span.bars.filter((b) => b.row >= ALL_DAY_SHOWN && b.startCol <= i && i < b.startCol + b.span).length,
  )
  const colVisibleBarCount = days.map((_, i) =>
    span.bars.filter((b) => b.row < ALL_DAY_SHOWN && b.startCol <= i && i < b.startCol + b.span).length,
  )
  const colMarks = marks.map((xs, i) => {
    if (more) return { shown: xs, hidden: 0 }
    const budget = Math.max(0, ALL_DAY_SHOWN - colVisibleBarCount[i])
    return { shown: xs.slice(0, budget), hidden: Math.max(0, xs.length - budget) }
  })
  const colHiddenTotal = days.map((_, i) => (more ? 0 : colHiddenBars[i] + colMarks[i].hidden))
  const canCollapse = span.rows > ALL_DAY_SHOWN || marks.some((xs, i) => xs.length > Math.max(0, ALL_DAY_SHOWN - colVisibleBarCount[i]))
  const hasMarksOrMore = colMarks.some((m) => m.shown.length > 0) || colHiddenTotal.some((n) => n > 0)
  const gridHeight = FULL_DAY_HOURS * HOUR_PX

  return (
    <div className="min-w-0 overflow-hidden rounded-xl border bg-card" data-cal-grid={days.length}>
      <div ref={scrollRef} className="max-h-[min(700px,calc(100vh-210px))] min-h-[320px] overflow-y-auto" data-cal-scroll>
        <div className="sticky top-0 z-[4] bg-card">
          <div className="grid border-b" style={cols}>
            <span className="flex items-center justify-end pr-1.5 text-[11px] font-medium tabular-nums text-tertiary" title={tz} data-cal-tz-badge>
              {tzOffsetForRange(days, today, tz, now)}
            </span>
            {days.map((d) => (
              <a key={d} href={nav.day(d)} className="flex min-w-0 items-center gap-1.5 border-l px-2 py-2 hover:bg-accent/50" aria-current={d === today ? "date" : undefined} data-cal-day-head={d}>
                <span className={cn("type-footnote", d === today ? "font-medium text-foreground" : "text-muted-foreground")}>{weekdayLabel(d)}</span>
                <span className={cn("inline-flex h-6 min-w-6 items-center justify-center rounded-full px-1.5 type-headline tabular-nums", d === today ? "bg-primary font-semibold text-primary-foreground" : "text-foreground")} data-cal-day-num={d}>{Number(d.slice(8))}</span>
              </a>
            ))}
          </div>
          {hasAllDay && (
            <div className="grid border-b" style={{ gridTemplateColumns: "3.25rem minmax(0, 1fr)" }} data-cal-allday-row>
              <div className="flex flex-col items-end justify-between px-1.5 py-1.5">
                <span className="text-right type-label text-tertiary">{t("calendar:grid.allDay")}</span>
                {more && canCollapse && (
                  <button
                    type="button"
                    className="mt-1 type-label text-muted-foreground hover:text-foreground"
                    onClick={() => setMore(false)}
                    data-cal-allday-less
                  >
                    {t("calendar:grid.less")}
                  </button>
                )}
              </div>
              <div className="relative min-w-0">
                <div className="pointer-events-none absolute inset-0 grid" style={dayCols} aria-hidden>
                  {days.map((d) => (
                    <span key={d} className={cn("border-l", d === today && "bg-primary/[0.03]")} />
                  ))}
                </div>
                {visibleBars.length > 0 && (
                  <div className="relative z-[1] grid gap-y-1 py-1" style={dayCols} data-cal-allday-spans>
                    {visibleBars.map((bar) => (
                      <SpanChip key={bar.e.id} bar={bar} colors={colors} nav={nav} tz={tz} />
                    ))}
                  </div>
                )}
                {hasMarksOrMore && (
                  <div className={cn("relative z-[1] grid", visibleBars.length > 0 ? "pb-1" : "py-1")} style={dayCols}>
                    {days.map((d, i) => (
                      <div key={d} className="flex min-w-0 flex-col gap-0.5 px-1" data-cal-allday-cell={d}>
                        {colMarks[i].shown.map((m) => (
                          <MarkChip key={m.kind + m.todo.id} x={m} />
                        ))}
                        {colHiddenTotal[i] > 0 && (
                          <button
                            type="button"
                            className="px-1 text-left type-label text-muted-foreground hover:text-foreground"
                            onClick={() => setMore(true)}
                            data-cal-allday-more
                          >
                            {t("calendar:grid.more", { count: colHiddenTotal[i] })}
                          </button>
                        )}
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>
          )}
        </div>
        <div className="grid" style={cols}>
          <div className="relative" style={{ height: gridHeight }}>
            {Array.from({ length: FULL_DAY_HOURS }, (_, h) => {
              const hide = showsToday && Math.abs(h * 60 - nowMin) < NOW_LABEL_CLEARANCE_MIN
              return (
                <span
                  key={h}
                  className={cn("absolute right-1.5 text-[11px] tabular-nums text-tertiary", h > 0 && "-translate-y-1/2", hide && "opacity-0")}
                  style={{ top: h * HOUR_PX + (h ? 0 : 2) }}
                >
                  {String(h).padStart(2, "0")}:00
                </span>
              )
            })}
            {showsToday && (
              <span
                className="pointer-events-none absolute right-1 z-[3] -translate-y-1/2 rounded bg-card px-0.5 text-[11px] font-semibold tabular-nums text-destructive"
                style={{ top: (nowMin / 60) * HOUR_PX }}
                data-cal-now-label
              >
                {hmIn(now, tz)}
              </span>
            )}
          </div>
          {days.map((d, i) => (
            <div key={d} className={cn("relative border-l", d === today && "bg-primary/[0.03]")} style={{ height: gridHeight }} data-cal-col={d}>
              {Array.from({ length: FULL_DAY_HOURS - 1 }, (_, k) => <span key={k} className="pointer-events-none absolute inset-x-0 border-t border-border/70" style={{ top: (k + 1) * HOUR_PX }} aria-hidden />)}
              {placed[i].map((p) => <Block key={p.e.id} p={p} color={colorFor(colors, p.e)} nav={nav} tz={tz} narrow={narrow && p.cols > 1 && p.span === 1} />)}
              {d === today && (
                <div className="pointer-events-none absolute inset-x-0 z-[2] border-t-[1.5px] border-destructive" style={{ top: (nowMin / 60) * HOUR_PX }} data-cal-now aria-label={t("calendar:grid.now")}>
                  <span className="absolute -left-1 -top-[4.5px] size-2 rounded-full bg-destructive" />
                </div>
              )}
            </div>
          ))}
        </div>
      </div>
    </div>
  )
}

/** the marks under the grid: what dashed, a conflict dot and faded mean */
export function Legend() {
  const t = useT()
  return (
    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 px-1 type-footnote text-muted-foreground" data-cal-legend>
      <span className="inline-flex items-center gap-1.5"><span className="h-3 w-4 rounded-[3px] border border-dashed border-muted-foreground/60" aria-hidden />{t("calendar:legend.invite")}</span>
      <span className="inline-flex items-center gap-1.5"><span className="relative h-3 w-4 rounded-[3px] bg-muted ring-1 ring-destructive/50" aria-hidden><span className="absolute top-0.5 right-0.5 size-1 rounded-full bg-destructive" /></span>{t("calendar:legend.conflict")}</span>
      <span className="inline-flex items-center gap-1.5"><span className="h-3 w-4 rounded-[3px] bg-muted opacity-50" aria-hidden />{t("calendar:legend.declined")}</span>
      <span className="inline-flex items-center gap-1.5"><SquareIcon className="size-3" aria-hidden />{t("calendar:legend.due")}</span>
    </div>
  )
}

/* ───────── the month grid ───────── */
/** fixed row height for month-view spanning bars and timed rows (px) */
const MONTH_ROW_PX = 21

function MonthTimedRow({
  e,
  day,
  colors,
  nav,
  tz,
  style,
  onSelect,
}: {
  e: CalEvent
  day: string
  colors: Colors
  nav: Nav
  tz: string
  style?: CSSProperties
  onSelect?: () => void
}) {
  const t = useT(), title = useTitle()
  const c = colorFor(colors, e)
  const invite = awaitsReply(e), clash = !!e.conflicts_with?.length, no = declined(e)
  const startsEarlier = dayIn(e.start_ms, tz) < day
  const clock = startsEarlier ? "…" : hmIn(e.start_ms, tz)
  const tip = `${title(e)} · ${hmIn(e.start_ms, tz)}–${hmIn(e.end_ms, tz)}${e.location ? " · " + e.location : ""} · ${e.calendar.name}${invite ? " · " + t("calendar:grid.invite") : ""}${clash ? " · " + t("calendar:grid.conflict") : ""}`
  return (
    <a
      href={nav.event(e.id)}
      style={style}
      title={tip}
      onClick={onSelect}
      className={cn(
        "mx-1 flex h-[21px] min-w-0 items-center gap-1 overflow-hidden rounded-[4px] px-1 text-left text-[12px] leading-none text-foreground outline-none hover:bg-accent/70 focus-visible:ring-2 focus-visible:ring-ring",
        no && "opacity-50",
        nav.selected === e.id && "bg-accent ring-1 ring-primary",
      )}
      data-cal-event={e.id}
      data-cal-month-event={e.id}
      data-cal-scope={e.calendar.scope ?? "mine"}
      data-cal-invite={invite || undefined}
      data-cal-conflict={clash || undefined}
      data-cal-declined={no || undefined}
    >
      <span
        className={cn("size-1.5 shrink-0 rounded-full", invite && "border-[1.5px] bg-transparent")}
        style={invite ? { borderColor: c } : { backgroundColor: c }}
        aria-hidden
      />
      <span className="shrink-0 text-[11px] tabular-nums text-muted-foreground">{clock}</span>
      <span className={cn("min-w-0 flex-1 truncate", no && "line-through")}>{title(e)}</span>
      {clash && <span className="size-1.5 shrink-0 rounded-full bg-destructive" aria-hidden />}
    </a>
  )
}

function MonthMorePopover({
  cell,
  col,
  colors,
  nav,
  tz,
}: {
  cell: MonthDayCell
  col: number
  colors: Colors
  nav: Nav
  tz: string
}) {
  const t = useT(), title = useTitle(), when = useWhen()
  const [open, setOpen] = useState(false)
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        render={
          <button
            type="button"
            style={{ gridColumn: col + 1, gridRow: cell.startRow + cell.shown.length + 1 }}
            className="mx-1 flex h-[21px] min-w-0 items-center rounded-[4px] px-1 text-left text-[11px] font-medium text-muted-foreground hover:bg-accent/60 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
            data-cal-month-more={cell.day}
          />
        }
      >
        <span className="truncate">{t("calendar:grid.more", { count: cell.hidden })}</span>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-[min(300px,calc(100vw-24px))] gap-0 rounded-xl p-2.5" data-cal-month-popover={cell.day}>
        <div className="mb-2 flex items-center justify-between gap-2 border-b pb-1.5">
          <span className="type-callout font-medium">{dayLong(cell.day)}</span>
          <a href={nav.day(cell.day)} onClick={() => setOpen(false)} className="type-footnote text-muted-foreground hover:text-foreground" data-cal-month-popover-day={cell.day}>
            {t("calendar:grid.openDay")}
          </a>
        </div>
        <div className="flex max-h-[320px] flex-col gap-1 overflow-y-auto">
          {cell.allEvents.map((e) => {
            if (isBannerEvent(e)) {
              const c = colorFor(colors, e), invite = awaitsReply(e), no = declined(e), subscribed = e.calendar.scope === "subscribed"
              return (
                <a
                  key={e.id}
                  href={nav.event(e.id)}
                  onClick={() => setOpen(false)}
                  style={invite ? { borderColor: c } : { ...tint(c, subscribed ? 15 : 20), borderLeftColor: c }}
                  title={`${title(e)} · ${bannerRangeText(e, tz, when)} · ${e.calendar.name}`}
                  className={cn(
                    "flex min-h-6 min-w-0 items-center gap-1 rounded-[5px] px-2 py-0.5 type-label text-foreground hover:brightness-95",
                    invite ? "border border-dashed bg-card/60" : subscribed ? "border-l-2" : "border-l-[3px]",
                    no && "opacity-55",
                  )}
                  data-cal-month-popover-event={e.id}
                >
                  {!e.all_day && dayIn(e.start_ms, tz) === cell.day && (
                    <span className="shrink-0 tabular-nums text-muted-foreground">{hmIn(e.start_ms, tz)}</span>
                  )}
                  <span className={cn("truncate font-medium", no && "line-through")}>{title(e)}</span>
                </a>
              )
            }
            return (
              <MonthTimedRow
                key={e.id}
                e={e}
                day={cell.day}
                colors={colors}
                nav={nav}
                tz={tz}
                style={{ marginInline: 0 }}
                onSelect={() => setOpen(false)}
              />
            )
          })}
          {cell.allMarks.map((m) => (
            <MarkChip key={m.kind + m.todo.id} x={m} />
          ))}
        </div>
      </PopoverContent>
    </Popover>
  )
}

/** Month view: Monday–Sunday weeks covering `day`'s month, reusing `layoutSpan` for continuous cross-day bars,
 *  compact "HH:MM Title" rows per cell, and an affectUI Popover when a day overflows. */
export function MonthGrid({
  day,
  events,
  todos,
  tz,
  now,
  nav,
  colors,
}: {
  day: string
  events: CalEvent[]
  todos: Todo[]
  tz: string
  now: number
  nav: Nav
  colors: Colors
}) {
  const t = useT()
  const today = dayIn(now, tz), month = day.slice(0, 7)
  const overdueTick = todos.reduce(
    (n, x) => (x.state === "open" && x.kind === "todo" && (x.due != null || x.due_date != null) && isOverdue(x, now) ? n + 1 : n),
    0,
  )
  const weeks = useMemo(
    () => layoutMonth(events, todos, day, tz, now),
    // `today` + `overdueTick` capture every time-dependent transition (`isOverdue`) so clicks and quiet minute ticks hit cache.
    [events, todos, day, tz, today, overdueTick], // eslint-disable-line react-hooks/exhaustive-deps
  )
  const todayCol = weeks.some((w) => w.days.includes(today)) ? weeks[0].days.findIndex((_, i) => weeks.some((w) => w.days[i] === today)) : -1
  return (
    <div className="min-w-0 overflow-hidden rounded-xl border bg-card" data-cal-month-grid={month}>
      <div className="grid border-b" style={{ gridTemplateColumns: "1.75rem repeat(7, minmax(0, 1fr))" }}>
        <span />
        {weeks[0].days.map((d, i) => (
          <div
            key={d}
            className={cn("border-l px-2 py-1.5 type-footnote", i === todayCol ? "font-medium text-foreground" : "text-muted-foreground")}
          >
            {weekdayLabel(d)}
          </div>
        ))}
      </div>
      {weeks.map((week, wIdx) => (
        <div
          key={week.days[0]}
          className={cn("grid", wIdx > 0 && "border-t")}
          style={{ gridTemplateColumns: "1.75rem minmax(0, 1fr)" }}
          data-cal-month-week={week.days[0]}
        >
          <span
            className="flex items-start justify-center pt-2 text-[11px] tabular-nums text-tertiary/80"
            title={t("calendar:grid.weekNum", { n: week.weekNumber })}
            data-cal-week-num={week.weekNumber}
          >
            {week.weekNumber}
          </span>
          <div className="relative min-w-0">
            <div className="pointer-events-none absolute inset-0 grid grid-cols-7" aria-hidden>
              {week.days.map((d) => {
                const outside = d.slice(0, 7) !== month
                return <span key={d} className={cn("border-l", outside && "bg-muted/25", d === today && "bg-primary/[0.03]")} />
              })}
            </div>
            <div className="relative z-[1] grid grid-cols-7">
              {week.days.map((d, col) => {
                const outside = d.slice(0, 7) !== month
                const isToday = d === today
                const showMonth = !isToday && (d.endsWith("-01") || (wIdx === 0 && col === 0 && outside))
                return (
                  <div key={d} className="flex items-center px-1.5 pt-1.5 pb-1" data-cal-month-cell={d} data-cal-outside={outside || undefined}>
                    <a
                      href={nav.day(d)}
                      aria-current={isToday ? "date" : undefined}
                      aria-label={dayLong(d)}
                      className={cn(
                        "inline-flex h-6 min-w-6 items-center justify-center rounded-full px-1.5 text-[12px] tabular-nums transition-colors hover:bg-accent",
                        isToday
                          ? "bg-primary font-semibold text-primary-foreground hover:bg-primary"
                          : outside
                            ? "text-tertiary/80"
                            : "font-medium text-foreground",
                      )}
                      data-cal-month-date={d}
                    >
                      {showMonth ? dayLabel(d) : Number(d.slice(8))}
                    </a>
                  </div>
                )
              })}
            </div>
            <div
              className="relative z-[1] grid grid-cols-7 gap-y-0.5 pb-1.5"
              style={{ gridAutoRows: `${MONTH_ROW_PX}px`, minHeight: `${MONTH_ROW_PX * 4 + 14}px` }}
            >
              {week.bars.map((bar) => (
                <SpanChip key={bar.e.id} bar={bar} colors={colors} nav={nav} tz={tz} compact />
              ))}
              {week.cells.flatMap((cell, col) => [
                ...cell.shown.map((item, idx) => {
                  const pos: CSSProperties = { gridColumn: col + 1, gridRow: cell.startRow + idx + 1 }
                  return item.kind === "event"
                    ? <MonthTimedRow key={item.e.id} e={item.e} day={cell.day} colors={colors} nav={nav} tz={tz} style={pos} />
                    : <MarkChip key={item.mark.kind + item.mark.todo.id} x={item.mark} compact style={pos} />
                }),
                ...(cell.hidden > 0
                  ? [<MonthMorePopover key={`more-${cell.day}`} cell={cell} col={col} colors={colors} nav={nav} tz={tz} />]
                  : []),
              ])}
            </div>
          </div>
        </div>
      ))}
    </div>
  )
}

/* ───────── the agenda ───────── */
/** The agenda: each day that has something, its deadlines and goals, then its events in order with their time, calendar,
 *  place and what to look at (an invitation to answer, a conflict). */
export function AgendaList({ days, events, todos, tz, now, nav, colors }: { days: string[]; events: CalEvent[]; todos: Todo[]; tz: string; now: number; nav: Nav; colors: Colors }) {
  const t = useT(), title = useTitle(), when = useWhen()
  const today = dayIn(now, tz)
  const rows = days.map((d) => ({ d, xs: events.filter((e) => e.status !== "cancelled" && onDay(e, d, tz)).sort((a, b) => Number(isBannerEvent(b)) - Number(isBannerEvent(a)) || a.start_ms - b.start_ms), marks: marksOn(todos, d, tz, now) }))
    .filter((r) => r.xs.length || r.marks.length)
  if (!rows.length) return <div className="rounded-xl border border-dashed px-4 py-10 text-center type-callout text-muted-foreground" data-cal-agenda-empty>{t("calendar:agenda.none", { count: days.length })}</div>
  return (
    <div className="flex flex-col gap-6" data-cal-agenda>
      {rows.map(({ d, xs, marks }) => (
        <section key={d} className="min-w-0" data-cal-agenda-day={d}>
          <a href={nav.day(d)} className={cn("mb-1.5 flex items-center gap-2 px-1 type-label hover:text-foreground", d === today ? "font-semibold text-foreground" : "text-tertiary")}>
            {dayLong(d)}{d === today ? <span className="rounded-full bg-primary px-1.5 py-0.5 text-[11px] leading-none font-semibold text-primary-foreground" data-cal-agenda-today>{t("calendar:agenda.today")}</span> : d === plusDays(today, 1) ? <span>{t("calendar:agenda.tomorrow")}</span> : null}
          </a>
          {marks.length > 0 && <div className="mb-1.5 flex flex-wrap gap-1.5 px-1">{marks.map((m) => <span key={m.kind + m.todo.id} className="max-w-full"><MarkChip x={m} /></span>)}</div>}
          <div className="flex flex-col">
            {xs.map((e) => {
              const c = colorFor(colors, e), invite = awaitsReply(e), clash = !!e.conflicts_with?.length, past = !e.all_day && e.end_ms <= now
              return (
                <a key={e.id} href={nav.event(e.id)} className={cn("flex min-h-14 items-stretch gap-3 rounded-lg px-1 py-2 hover:bg-accent", nav.selected === e.id && "bg-accent", (past || declined(e)) && "opacity-60")} data-cal-agenda-event={e.id}>
                  <span className="flex w-12 shrink-0 flex-col pt-0.5 type-footnote tabular-nums text-muted-foreground">
                    {e.all_day ? <span>{t("calendar:grid.allDay")}</span> : <><span className="text-foreground">{onDay(e, d, tz) && dayIn(e.start_ms, tz) === d ? hmIn(e.start_ms, tz) : "…"}</span><span>{dayIn(e.end_ms - 1, tz) === d ? hmIn(e.end_ms, tz) : "…"}</span></>}
                  </span>
                  <span className={cn("w-[3px] shrink-0 rounded-full", invite && "w-0 border-l-[3px] border-dotted")} style={invite ? { borderColor: c } : { backgroundColor: c }} aria-hidden />
                  <span className="min-w-0 flex-1">
                    <span className={cn("block truncate type-body", declined(e) && "line-through")}>{title(e)}</span>
                    <span className="flex min-w-0 flex-wrap items-center gap-x-1.5 type-footnote text-muted-foreground">
                      <span className="truncate">{e.calendar.name}</span>
                      {e.location && <><span aria-hidden>·</span><span className="max-w-48 truncate">{e.location}</span></>}
                      {e.all_day && e.end && e.end !== e.start && <><span aria-hidden>·</span><span>{when(e, tz)}</span></>}
                      {invite && <><span aria-hidden>·</span><span className="text-attention">{t("calendar:grid.invite")}</span></>}
                      {clash && <><span aria-hidden>·</span><span className="text-destructive">{t("calendar:grid.conflict")}</span></>}
                      {declined(e) && <><span aria-hidden>·</span><span>{t("calendar:grid.declined")}</span></>}
                    </span>
                  </span>
                </a>
              )
            })}
          </div>
        </section>
      ))}
    </div>
  )
}

/** a phone's week strip over the agenda: the seven days of the week, today circled, the first day shown marked */
export function WeekStrip({ days, today, start, nav }: { days: string[]; today: string; start: string; nav: Nav }) {
  return (
    <div className="grid grid-cols-7 gap-1" data-cal-strip>
      {days.map((d) => (
        <a key={d} href={nav.day(d)} className="flex flex-col items-center gap-1 rounded-lg py-1 hover:bg-accent" aria-current={d === start ? "date" : undefined} data-cal-strip-day={d}>
          <span className="type-label text-tertiary">{weekdayNarrow(d)}</span>
          <span className={cn("flex size-8 items-center justify-center rounded-full type-callout tabular-nums",
            d === today ? "bg-primary font-semibold text-primary-foreground" : d === start ? "bg-muted font-semibold text-foreground" : "text-foreground")}>{Number(d.slice(8))}</span>
        </a>
      ))}
    </div>
  )
}

/* ───────── the week view's rail ───────── */
/** a month to jump around in: ISO week numbers, the days a view shows marked, today circled; its own arrows flip the month */
export function MiniMonth({ day, today, shown, nav }: { day: string; today: string; shown: string[]; nav: Nav }) {
  const t = useT()
  const [anchor, setAnchor] = useState(day.slice(0, 8) + "01")
  const weeks = monthGrid(anchor), month = anchor.slice(0, 7), shownSet = new Set(shown)
  const flip = (n: number) => { const [y, m] = anchor.split("-").map(Number), k = y * 12 + m - 1 + n; setAnchor(`${Math.floor(k / 12)}-${String((k % 12) + 1).padStart(2, "0")}-01`) }
  return (
    <div className="px-1" data-cal-month={month}>
      <div className="mb-1 flex items-center gap-1">
        <span className="flex-1 type-callout font-medium">{monthLabel(anchor)}</span>
        <button type="button" className="rounded-md p-1 text-muted-foreground hover:bg-accent hover:text-foreground" onClick={() => flip(-1)} aria-label={t("calendar:rail.prevMonth")} data-cal-month-prev><ChevronLeftIcon className="size-4" /></button>
        <button type="button" className="rounded-md p-1 text-muted-foreground hover:bg-accent hover:text-foreground" onClick={() => flip(1)} aria-label={t("calendar:rail.nextMonth")} data-cal-month-next><ChevronRightIcon className="size-4" /></button>
      </div>
      <div className="grid grid-cols-[1.125rem_repeat(7,minmax(0,1fr))] text-center">
        <span />
        {weeks[0].map((d) => <span key={d} className="py-1 type-label text-tertiary">{weekdayNarrow(d)}</span>)}
        {weeks.flatMap((w) => [
          <span key={"w" + w[0]} className="my-0.5 flex items-center justify-center text-[10px] tabular-nums text-tertiary/65" title={t("calendar:grid.weekNum", { n: isoWeekNumber(w[0]) })}>{isoWeekNumber(w[0])}</span>,
          ...w.map((d) => (
            <a key={d} href={nav.day(d)} aria-label={dayLong(d)} aria-current={d === today ? "date" : undefined}
              className={cn("mx-auto my-0.5 flex size-6 items-center justify-center rounded-md text-[12px] tabular-nums hover:bg-accent",
                d.slice(0, 7) !== month ? "text-tertiary/70" : "text-foreground/85", shownSet.has(d) && "bg-muted", d === today && "bg-primary font-semibold text-primary-foreground hover:bg-primary")}
              data-cal-month-day={d}>{Number(d.slice(8))}</a>
          )),
        ])}
      </div>
    </div>
  )
}

/** how fresh one calendar is, in a few words */
function fresh(c: CalSource["calendars"][number], s: CalSource, t: ReturnType<typeof useT>, now: number) {
  if (!c.enabled) return { text: t("calendar:rail.off"), state: c.sync_state, bad: false, title: c.sync_error ?? undefined }
  if (isSourcePaused(s)) {
    return {
      text: t("calendar:rail.paused"),
      state: "paused" as const,
      bad: false,
      title: c.synced_at ? t("calendar:rail.pausedAt", { ago: ago(c.synced_at, { now }) }) : t("calendar:rail.notYet"),
    }
  }
  if (c.sync_state === "error") return { text: t("calendar:rail.failed"), state: c.sync_state, bad: true, title: c.sync_error ?? undefined }
  if (!c.synced_at) return { text: t("calendar:rail.notYet"), state: c.sync_state, bad: false, title: undefined }
  return { text: ago(c.synced_at, { now }), state: c.sync_state, bad: false, title: undefined }
}
/** The calendar rail grouped into Managed (mine), Subscribed (default shown, toggleable & colorable),
 *  each contact's free/busy calendars (used for finding common time), and any unassigned free/busy-only calendars.
 *  Group collapse states and per-calendar visibility persist across reloads and views via localStorage. */
export function SourcesRail({
  sources,
  colors,
  hidden,
  onToggle,
  onColor,
  now,
}: {
  sources: CalSource[]
  colors: Colors
  hidden: Set<string>
  onToggle: (id: string) => void
  onColor?: (id: string, color: string | null) => void
  now: number
}) {
  const t = useT()
  const [groups, setGroups] = useState(readRailGroups)
  const setGroupOpen = (k: "managed" | "subscribed", open: boolean) => {
    setGroups((prev) => {
      const next = { ...prev, [k]: open }
      writeRailGroups(next)
      return next
    })
  }
  const all = sources.flatMap((s) => s.calendars.filter((c) => !c.gone).map((c) => ({ c, s })))
  const { managed, subscribed, others, unassigned } = groupCalendars(all)
  const subscribedVisible = subscribed.filter((x) => x.c.enabled && !hidden.has(x.c.id)).length

  const line = ({ c, s }: (typeof all)[number], toggle: boolean) => {
    const f = fresh(c, s, t, now), color = colors.get(c.id) ?? "var(--series-other)"
    const paused = isSourcePaused(s), readOnly = isSourceReadOnly(s)
    return (
      <li
        key={c.id}
        className="group flex min-h-8 items-center gap-1.5 rounded-md px-1 hover:bg-accent/50"
        data-cal-source={c.id}
        data-cal-source-scope={c.scope}
        data-cal-source-paused={paused ? "true" : undefined}
        data-cal-source-readonly={readOnly ? "true" : undefined}
      >
        {toggle ? (
          <span className="flex shrink-0" style={{ "--aui-primary": color } as CSSProperties}>
            <Checkbox
              checked={!hidden.has(c.id) && c.enabled}
              disabled={!c.enabled}
              onCheckedChange={() => onToggle(c.id)}
              aria-label={t("calendar:rail.show", { name: c.name })}
              data-cal-source-toggle={c.id}
            />
          </span>
        ) : (
          <span className="size-2.5 shrink-0 rounded-full" style={{ backgroundColor: color }} aria-hidden />
        )}
        <a href={`#/settings/connections/connections/${encodeURIComponent(s.connection_id)}?focus=calendar`} className="min-w-0 flex-1 truncate type-footnote text-foreground/85 hover:text-foreground" title={c.name}>{c.name}</a>
        {toggle && onColor && !readOnly && (
          <CalendarColorPicker
            id={c.id}
            name={c.name}
            color={color}
            colorSet={c.color_set}
            disabled={readOnly}
            onPick={(hex) => onColor(c.id, hex)}
            triggerClassName="opacity-70 transition-opacity [@media(hover:hover)]:opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 data-[popup-open]:opacity-100"
          />
        )}
        <span className={cn("shrink-0 type-label", f.bad ? "text-destructive" : paused ? "text-muted-foreground" : "text-tertiary")} title={f.title} data-cal-source-state={f.state}>{f.text}</span>
      </li>
    )
  }

  return (
    <div className="flex flex-col gap-4" data-cal-sources>
      <Collapsible open={groups.managed} onOpenChange={(o) => setGroupOpen("managed", o)} data-cal-sources-managed>
        <CollapsibleTrigger className="mb-1 flex w-full items-center gap-1 px-1 text-left type-label text-tertiary hover:text-foreground" data-cal-group-trigger="managed">
          <ChevronDownIcon className={cn("size-3.5 shrink-0 transition-transform", !groups.managed && "-rotate-90")} aria-hidden />
          <span className="flex-1">{t("calendar:rail.managed")}</span>
        </CollapsibleTrigger>
        <CollapsibleContent>
          {managed.length ? <ul>{managed.map((x) => line(x, true))}</ul> : <p className="px-1 type-footnote text-muted-foreground">{t("calendar:rail.noneMine")}</p>}
        </CollapsibleContent>
      </Collapsible>

      {subscribed.length > 0 && (
        <Collapsible open={groups.subscribed} onOpenChange={(o) => setGroupOpen("subscribed", o)} data-cal-sources-subscribed>
          <CollapsibleTrigger className="mb-1 flex w-full items-center gap-1 px-1 text-left type-label text-tertiary hover:text-foreground" data-cal-group-trigger="subscribed">
            <ChevronDownIcon className={cn("size-3.5 shrink-0 transition-transform", !groups.subscribed && "-rotate-90")} aria-hidden />
            <span className="flex-1">{t("calendar:rail.subscribed")}</span>
            <span className="tabular-nums text-tertiary/80" data-cal-subscribed-count>
              {subscribedVisible < subscribed.length ? `${subscribedVisible}/${subscribed.length}` : subscribed.length}
            </span>
          </CollapsibleTrigger>
          <CollapsibleContent>
            <ul className="max-h-[min(420px,calc(100vh-380px))] overflow-y-auto pr-0.5">{subscribed.map((x) => line(x, true))}</ul>
          </CollapsibleContent>
        </Collapsible>
      )}

      {[...others].map(([name, xs]) => (
        <section key={name} data-cal-sources-others>
          <div className="mb-0.5 px-1 type-label text-tertiary">{t("calendar:rail.others", { name })}</div>
          <p className="mb-1 px-1 type-label text-muted-foreground">{t("calendar:rail.othersNote")}</p>
          <ul>{xs.map((x) => line(x, false))}</ul>
        </section>
      ))}

      {unassigned.length > 0 && (
        <section data-cal-sources-unassigned>
          <div className="mb-0.5 px-1 type-label text-tertiary">{t("calendar:rail.unassigned")}</div>
          <p className="mb-1 px-1 type-label text-muted-foreground">{t("calendar:rail.unassignedNote")}</p>
          <ul>{unassigned.map((x) => line(x, false))}</ul>
        </section>
      )}

      <a href="#/settings/connections" className="inline-flex items-center gap-1 px-1 type-footnote text-muted-foreground hover:text-foreground" data-cal-manage>{t("calendar:rail.manage")}</a>
    </div>
  )
}

