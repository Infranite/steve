import assert from "node:assert/strict"
import { test } from "node:test"
import {
  agendaDays, awaitsReply, BANNER_DURATION_MS, CALENDAR_PALETTE, countLiveFailedCalendars, dayIn, daysBetween, daysOf, eventDays, firstOfMonth, FULL_DAY_HOURS, groupCalendars, hmIn, indexMarksByDay, initialScrollMinutes, isBannerEvent, isDay, isMeeting, isoWeekday, isoWeekNumber, isSourcePaused, isSourceReadOnly, lastOfMonth, lastSyncedAtOf, layoutDay, layoutMonth, layoutMonthWeek, layoutSpan, layoutTimeGrid, marksOn,
  minutesOn, mondayOf, MONTH_CELL_MAX_ROWS, sameClock, monthGrid, monthWeeks, nextMeeting, plusDays, plusMonths, rangeOf, safeUrl, step, summarize, todoDay, tzOffsetForRange, tzOffsetLabel, colorOf,
} from "../src/calendar/model.ts"

/* every event and todo below is synthetic; the reader's zone is Asia/Shanghai (UTC+8, no daylight saving) unless a
 * test says otherwise. Wednesday 18 November 2026, 10:00 there. */
const TZ = "Asia/Shanghai"
const at = (d, h = 0, m = 0) => Date.UTC(2026, 10, d, h - 8, m)
const NOW = at(18, 10)
let n = 0
const ev = (start, end, extra = {}) => ({
  id: "ev" + ++n, meeting_id: null, calendar: { id: "cal1", name: "Work" }, title: "Event " + n, all_day: false,
  start_ms: start, end_ms: end, start: "", end: "", status: "confirmed", busy_only: false, version: 1, ...extra,
})
const allDay = (from, to, extra = {}) => ev(0, 0, { all_day: true, start: from, end: to, ...extra })
const todo = (extra = {}) => ({
  id: "td" + ++n, text: "todo " + n, state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: null, due_date: null,
  origin: { kind: "requested", by: "owner" }, writer: "u1", created: 0, updated: 0, closed: null, kind: "todo", parent: null, target_date: null,
  remind_at: null, snooze_until: null, block_event: null, pri: 0, star: false, recur: null, progress: null, sources: [], people: [], ...extra,
})

test("days and times are read in the reader's zone, not the browser's", () => {
  /* 23:30 UTC on the 17th is already the 18th in Shanghai and still the 17th in New York */
  const t = Date.UTC(2026, 10, 17, 23, 30)
  assert.equal(dayIn(t, TZ), "2026-11-18")
  assert.equal(hmIn(t, TZ), "07:30")
  assert.equal(dayIn(t, "America/New_York"), "2026-11-17")
  assert.equal(hmIn(t, "America/New_York"), "18:30")
  /* midnight is 00:00, never 24:00 */
  assert.equal(hmIn(at(19, 0), TZ), "00:00")
  assert.equal(sameClock(t, TZ, "Asia/Taipei"), true)
  assert.equal(sameClock(t, TZ, "America/New_York"), false)
  /* an unknown zone falls back to UTC instead of throwing */
  assert.equal(dayIn(t, "Not/AZone"), "2026-11-17")
})

test("day arithmetic is on the calendar: months, years, weekdays, a six-week month", () => {
  assert.equal(plusDays("2026-12-31", 1), "2027-01-01")
  assert.equal(plusDays("2026-03-01", -1), "2026-02-28")
  assert.equal(daysBetween("2026-11-16", "2026-11-22"), 6)
  assert.equal(isoWeekday("2026-11-18"), 3)
  assert.equal(isoWeekday("2026-11-22"), 7)
  assert.equal(mondayOf("2026-11-22"), "2026-11-16")
  assert.equal(mondayOf("2026-11-16"), "2026-11-16")
  const g = monthGrid("2026-11-18")
  assert.equal(g.length, 6)
  assert.deepEqual([g[0][0], g[5][6]], ["2026-10-26", "2026-12-06"])
  assert.ok(isDay("2026-02-28") && !isDay("2026-02-30") && !isDay("2026-11-18T10:00") && !isDay(null))
})

test("each view reads whole days around its day; back and forth move by its length", () => {
  assert.deepEqual(rangeOf("day", "2026-11-18"), { from: "2026-11-18", to: "2026-11-18" })
  assert.deepEqual(rangeOf("week", "2026-11-18"), { from: "2026-11-16", to: "2026-11-22" })
  assert.deepEqual(rangeOf("three", "2026-11-18"), { from: "2026-11-18", to: "2026-11-20" })
  assert.deepEqual(rangeOf("agenda", "2026-11-18"), { from: "2026-11-18", to: "2026-12-01" })
  assert.equal(daysOf("week", "2026-11-18").length, 7)
  assert.equal(step("day", "2026-11-18", -1), "2026-11-17")
  assert.equal(step("week", "2026-11-18", 1), "2026-11-23")
  assert.equal(step("three", "2026-11-18", 1), "2026-11-21")
  assert.equal(step("agenda", "2026-11-18", -1), "2026-11-11")
})

test("an event's days and minutes: clipped at midnight, an end at midnight stays on its day", () => {
  const night = ev(at(18, 22), at(19, 2))
  assert.deepEqual(eventDays(night, TZ), ["2026-11-18", "2026-11-19"])
  assert.deepEqual(minutesOn(night, "2026-11-18", TZ), [22 * 60, 24 * 60, false, true])
  assert.deepEqual(minutesOn(night, "2026-11-19", TZ), [0, 2 * 60, true, false])
  const late = ev(at(18, 23), at(19, 0))
  assert.deepEqual(eventDays(late, TZ), ["2026-11-18", "2026-11-18"])
  assert.deepEqual(minutesOn(late, "2026-11-18", TZ), [23 * 60, 24 * 60, false, false])
  /* an all-day event is on its dates, the last one inclusive */
  assert.deepEqual(eventDays(allDay("2026-11-20", "2026-11-21"), TZ), ["2026-11-20", "2026-11-21"])
})

test("overlapping events share the width; the next group starts over", () => {
  const a = ev(at(18, 14), at(18, 15), { id: "a" }), b = ev(at(18, 14, 30), at(18, 15), { id: "b" })
  const c = ev(at(18, 14, 45), at(18, 16), { id: "c" }), d = ev(at(18, 16), at(18, 17), { id: "d" })
  const e = ev(at(18, 9), at(18, 9, 5), { id: "e" }), x = ev(at(18, 11), at(18, 12), { id: "x", status: "cancelled" })
  const p = Object.fromEntries(layoutDay([d, c, b, a, e, x], "2026-11-18", TZ).map((q) => [q.e.id, q]))
  assert.equal(p.x, undefined, "a cancelled event is not drawn")
  assert.deepEqual([p.a.col, p.b.col, p.c.col], [0, 1, 2])
  assert.deepEqual([p.a.cols, p.b.cols, p.c.cols], [3, 3, 3])
  assert.deepEqual([p.d.col, p.d.cols], [0, 1], "starts when c ends: a group of its own")
  assert.deepEqual([p.e.top, p.e.bottom], [9 * 60, 9 * 60 + 22], "a short event still gets room")
  /* a column freed inside a group is used again, and blocks expand rightward into free adjacent columns */
  const f = ev(at(18, 10), at(18, 12), { id: "f" }), g = ev(at(18, 10), at(18, 11), { id: "g" }), h = ev(at(18, 10, 30), at(18, 11), { id: "h" }), k = ev(at(18, 11), at(18, 12), { id: "k" })
  const q = Object.fromEntries(layoutDay([f, g, h, k], "2026-11-18", TZ).map((y) => [y.e.id, y]))
  assert.deepEqual([q.f.col, q.f.cols, q.f.span], [0, 3, 1])
  assert.deepEqual([q.g.col, q.g.cols, q.g.span], [1, 3, 1])
  assert.deepEqual([q.h.col, q.h.cols, q.h.span], [2, 3, 1])
  assert.deepEqual([q.k.col, q.k.cols, q.k.span], [1, 3, 2], "expands across free col 2 after h ends")
})

test("24-hour scrollable timeline defaults to 07:30, pulls earlier for dawn events, and formats GMT offset", () => {
  assert.equal(FULL_DAY_HOURS, 24)
  assert.equal(initialScrollMinutes([[]]), 7 * 60 + 30)
  const daytime = layoutDay([ev(at(18, 10), at(18, 11))], "2026-11-18", TZ)
  assert.equal(initialScrollMinutes([daytime]), 7 * 60 + 30)
  const early = layoutDay([ev(at(18, 6, 30), at(18, 7))], "2026-11-18", TZ)
  assert.equal(initialScrollMinutes([early]), 5 * 60 + 30)
  const midnight = layoutDay([ev(at(18, 0, 15), at(18, 1))], "2026-11-18", TZ)
  assert.equal(initialScrollMinutes([midnight]), 0)
  assert.equal(tzOffsetLabel("Asia/Shanghai", NOW), "GMT+8")
  assert.equal(tzOffsetLabel("America/New_York", Date.UTC(2026, 0, 15, 12)), "GMT-5")
  assert.equal(tzOffsetLabel("America/New_York", Date.UTC(2026, 6, 15, 12)), "GMT-4")
  assert.equal(tzOffsetLabel("Not/AZone", NOW), "GMT")

  // tzOffsetForRange: browsing across DST seasons reflects the viewed range's offset, not today's
  const winterNow = Date.UTC(2026, 0, 15, 17, 0) // 2026-01-15 12:00 EST (GMT-5)
  const summerNow = Date.UTC(2026, 6, 15, 16, 0) // 2026-07-15 12:00 EDT (GMT-4)
  assert.equal(tzOffsetForRange(daysOf("week", "2026-01-15"), "2026-01-15", "America/New_York", winterNow), "GMT-5")
  assert.equal(tzOffsetForRange(daysOf("week", "2026-07-15"), "2026-01-15", "America/New_York", winterNow), "GMT-4")
  assert.equal(tzOffsetForRange(["2026-03-09"], "2026-01-15", "America/New_York", winterNow), "GMT-4")
  assert.equal(tzOffsetForRange(["2026-11-02"], "2026-07-15", "America/New_York", summerNow), "GMT-5")

  // DST transition days (23h spring-forward 2026-03-08, 25h fall-back 2026-11-01 in America/New_York)
  const springEv = ev(Date.UTC(2026, 2, 8, 6, 30), Date.UTC(2026, 2, 8, 7, 30), { id: "dst_spring" }) // 01:30 EST -> 03:30 EDT
  assert.deepEqual(minutesOn(springEv, "2026-03-08", "America/New_York"), [90, 210, false, false])
  const fallEv = ev(Date.UTC(2026, 10, 1, 14, 0), Date.UTC(2026, 10, 1, 15, 0), { id: "dst_fall" }) // 09:00 EST -> 10:00 EST
  assert.deepEqual(minutesOn(fallEv, "2026-11-01", "America/New_York"), [540, 600, false, false])
  assert.equal(layoutDay([fallEv], "2026-11-01", "America/New_York").length, 1)

  // layoutTimeGrid single-pass bucketing matches per-day layoutDay + layoutSpan + marksOn
  const wkDays = daysOf("week", "2026-11-18")
  const mixEvents = [
    allDay("2026-11-16", "2026-11-18", { id: "g_span" }),
    ev(at(18, 10), at(18, 11), { id: "g_a" }),
    ev(at(18, 10, 30), at(18, 11, 30), { id: "g_b" }),
    ev(at(18, 22), at(19, 1), { id: "g_overnight" }),
    ev(at(19, 9), at(19, 10), { id: "g_cancel", status: "cancelled" }),
  ]
  const mixTodos = [todo({ due_date: "2026-11-16", id: "g_td" }), todo({ kind: "goal", target_date: "2026-11-20", id: "g_goal" })]
  assert.deepEqual(layoutTimeGrid(mixEvents, mixTodos, wkDays, TZ, NOW), {
    placed: wkDays.map((d) => layoutDay(mixEvents, d, TZ)),
    span: layoutSpan(mixEvents, wkDays, TZ),
    marks: wkDays.map((d) => marksOn(mixTodos, d, TZ, NOW)),
  })
})

test("the all-day row: todos due that day in the reader's zone, overdue marked, goals' target days first", () => {
  const timed = todo({ due: Date.UTC(2026, 10, 17, 23, 0) }) /* 07:00 on the 18th in Shanghai */
  const dated = todo({ due_date: "2026-11-18", star: true })
  const goal = todo({ kind: "goal", target_date: "2026-11-18" })
  const done = todo({ due_date: "2026-11-18", state: "done" })
  const other = todo({ due_date: "2026-11-19" })
  assert.equal(todoDay(timed, TZ), "2026-11-18")
  assert.equal(todoDay(timed, "America/New_York"), "2026-11-17")
  const m = marksOn([timed, dated, goal, done, other], "2026-11-18", TZ, NOW)
  assert.deepEqual(m.map((x) => [x.kind, x.todo.id]), [["goal", goal.id], ["todo", dated.id], ["todo", timed.id]])
  assert.equal(m[2].overdue, true, "07:00 has passed at 10:00")
})

test("the day's summary counts by rules and is quiet when nothing is on", () => {
  const a = ev(at(18, 14), at(18, 15), { id: "a", conflicts_with: ["b"] }), b = ev(at(18, 14, 30), at(18, 15), { id: "b", conflicts_with: ["a"] })
  const inv = ev(at(18, 16), at(18, 17), { id: "inv", my_rsvp: "needs_action" })
  const no = ev(at(18, 11), at(18, 12), { id: "no", my_rsvp: "declined" })
  const holiday = allDay("2026-11-18", "2026-11-18")
  const tomorrow = ev(at(19, 9), at(19, 10))
  const todos = [todo({ due_date: "2026-11-18" }), todo({ due_date: "2026-11-14" }), todo({ due_date: "2026-11-18", snooze_until: at(19, 9) }),
    todo({ kind: "goal", target_date: "2026-11-20" }), todo({ kind: "goal", target_date: "2026-12-20" })]
  const s = summarize([a, b, inv, no, holiday, tomorrow], todos, "2026-11-18", TZ, NOW)
  assert.equal(s.meetings, 3, "declined and all-day ones are no meetings")
  assert.deepEqual(s.conflicts.map((e) => e.id), ["a", "b"])
  assert.deepEqual(s.invites.map((e) => e.id), ["inv"])
  assert.deepEqual([s.dueToday.length, s.overdue.length, s.goals.length, s.quiet], [1, 1, 1, false])
  assert.equal(awaitsReply(inv), true)
  assert.equal(summarize([tomorrow, holiday], [], "2026-11-18", TZ, NOW).quiet, true)
})

test("the next meeting: on now or next, never a declined, cancelled or finished one", () => {
  const past = ev(at(18, 8), at(18, 9)), on = ev(at(18, 9, 30), at(18, 10, 30), { id: "on" })
  const no = ev(at(18, 10, 15), at(18, 11), { my_rsvp: "declined" }), later = ev(at(18, 11), at(18, 12), { id: "later" })
  assert.equal(nextMeeting([later, no, on, past], NOW).id, "on")
  assert.equal(nextMeeting([later, no, past], NOW).id, "later")
  assert.equal(nextMeeting([past], NOW), null)
})

test("the agenda lists days with something, all-day first, cancelled left out", () => {
  const a = ev(at(18, 15), at(18, 16), { id: "a" }), b = ev(at(18, 9), at(18, 10), { id: "b" })
  const c = allDay("2026-11-18", "2026-11-19", { id: "c" }), x = ev(at(20, 9), at(20, 10), { status: "cancelled" })
  const days = agendaDays([a, b, c, x], daysOf("three", "2026-11-18"), TZ)
  assert.deepEqual(days.map(([d, xs]) => [d, xs.map((e) => e.id)]), [["2026-11-18", ["c", "b", "a"]], ["2026-11-19", ["c"]]])
})

test("colours and links", () => {
  assert.equal(colorOf("#3e63dd", 0), "#3e63dd")
  assert.equal(colorOf(null, 0), "var(--series-1)")
  assert.equal(colorOf("red; background: url(x)", 6), "var(--series-2)")
  assert.ok(CALENDAR_PALETTE.length >= 8 && CALENDAR_PALETTE.every((c) => /^#[0-9a-f]{6}$/.test(c)))
  assert.equal(safeUrl("https://meet.example/abc"), "https://meet.example/abc")
  assert.equal(safeUrl("javascript:alert(1)"), null)
  assert.equal(safeUrl("file:///etc/passwd"), null)
  assert.equal(safeUrl(null), null)
})

test("subscribed calendars stay visible without counting as personal meetings, invites, or next meeting", () => {
  const mine = ev(at(18, 14), at(18, 15), { id: "mine", calendar: { id: "cal1", name: "Work", scope: "mine" } })
  const sub = ev(at(18, 10, 30), at(18, 11, 30), {
    id: "sub",
    calendar: { id: "cal_sub", name: "All-Hands", color: "#ef4444", scope: "subscribed" },
    my_rsvp: "needs_action",
  })
  assert.equal(isMeeting(mine), true)
  assert.equal(isMeeting(sub), false)
  assert.equal(awaitsReply(sub), false)
  assert.equal(nextMeeting([sub, mine], NOW)?.id, "mine")
  const s = summarize([sub, mine], [], "2026-11-18", TZ, NOW)
  assert.equal(s.meetings, 1)
  assert.equal(s.invites.length, 0)
  // Both still appear in the day's timeline layout and agenda
  assert.equal(layoutDay([sub, mine], "2026-11-18", TZ).length, 2)
  assert.deepEqual(agendaDays([sub, mine], ["2026-11-18"], TZ)[0][1].map((e) => e.id), ["sub", "mine"])
})

test("groupCalendars splits managed, subscribed, contact free/busy, and unassigned free/busy", () => {
  const items = [
    { c: { id: "m1", scope: "mine", party_id: "p_me", party_name: "Me" } },
    { c: { id: "s1", scope: "subscribed", party_id: null, party_name: null } },
    { c: { id: "s2", scope: "subscribed", party_id: null, party_name: null } },
    { c: { id: "p1", scope: "person", party_id: "p_ada", party_name: "Ada" } },
    { c: { id: "u1", scope: "unassigned", party_id: null, party_name: null } },
  ]
  const g = groupCalendars(items)
  assert.deepEqual(g.managed.map((x) => x.c.id), ["m1"])
  assert.deepEqual(g.subscribed.map((x) => x.c.id), ["s1", "s2"])
  assert.deepEqual([...g.others.keys()], ["Ada"])
  assert.deepEqual(g.unassigned.map((x) => x.c.id), ["u1"])
})

test("layoutSpan packs multi-day, cross-week, and >=24h banner events without crowding timed grid", () => {
  const week = daysOf("week", "2026-11-18") // Mon Nov 16 .. Sun Nov 22
  const crossLeft = allDay("2026-11-14", "2026-11-17", { id: "cross_l" }) // Sat..Tue -> cols 0..1 (span 2), cutStart
  const crossBoth = allDay("2026-11-15", "2026-11-24", { id: "cross_b" }) // Sun..Tue -> cols 0..6 (span 7), cutStart & cutEnd
  const midWeek = allDay("2026-11-18", "2026-11-20", { id: "mid" }) // Wed..Fri -> cols 2..4 (span 3), reuses row of cross_l
  const weekend = allDay("2026-11-21", "2026-11-22", { id: "wknd" }) // Sat..Sun -> cols 5..6 (span 2), reuses row of cross_l
  const timedLong = ev(at(19, 18), at(21, 22), { id: "long_52h" }) // Thu 18:00..Sat 22:00 (52h >= 24h) -> banner cols 3..5
  const overnight = ev(at(18, 22), at(19, 2), { id: "night_4h" }) // 4h < 24h -> stays in hourly timeline
  const cancelled = allDay("2026-11-18", "2026-11-19", { id: "cx", status: "cancelled" })
  const outOfWeek = allDay("2026-11-23", "2026-11-24", { id: "next_wk" })

  assert.equal(BANNER_DURATION_MS, 24 * 3_600_000)
  assert.equal(isBannerEvent(crossLeft), true)
  assert.equal(isBannerEvent(timedLong), true)
  assert.equal(isBannerEvent(overnight), false)

  // >= 24h banner event is excluded from hourly layoutDay, while 4h overnight stays in layoutDay
  const thuTimed = layoutDay([timedLong, overnight, crossBoth], "2026-11-19", TZ)
  assert.deepEqual(thuTimed.map((p) => p.e.id), ["night_4h"])

  const lay = layoutSpan([weekend, midWeek, crossLeft, crossBoth, timedLong, overnight, cancelled, outOfWeek], week, TZ)
  assert.equal(lay.rows, 3, "5 banner bars pack into 3 non-overlapping tracks")
  const byId = Object.fromEntries(lay.bars.map((b) => [b.e.id, b]))
  assert.equal(byId.night_4h, undefined)
  assert.equal(byId.cx, undefined)
  assert.equal(byId.next_wk, undefined)

  // Longest span at col 0 takes row 0
  assert.deepEqual([byId.cross_b.startCol, byId.cross_b.span, byId.cross_b.row, byId.cross_b.cutStart, byId.cross_b.cutEnd], [0, 7, 0, true, true])
  // Shorter span at col 0 takes row 1; midWeek (col 2..4) and weekend (col 5..6) pack right behind it on row 1!
  assert.deepEqual([byId.cross_l.startCol, byId.cross_l.span, byId.cross_l.row, byId.cross_l.cutStart, byId.cross_l.cutEnd], [0, 2, 1, true, false])
  assert.deepEqual([byId.mid.startCol, byId.mid.span, byId.mid.row, byId.mid.cutStart, byId.mid.cutEnd], [2, 3, 1, false, false])
  assert.deepEqual([byId.wknd.startCol, byId.wknd.span, byId.wknd.row, byId.wknd.cutStart, byId.wknd.cutEnd], [5, 2, 1, false, false])
  // 52h timed window (Thu..Sat = cols 3..5) overlaps mid and wknd on row 1, so drops to row 2
  assert.deepEqual([byId.long_52h.startCol, byId.long_52h.span, byId.long_52h.row, byId.long_52h.cutStart, byId.long_52h.cutEnd], [3, 3, 2, false, false])
  // Per-column counts match exact coverage
  assert.deepEqual(lay.perCol, [2, 2, 2, 3, 3, 3, 2])
})

test("month view weeks, stepping, ISO week numbers, and layoutMonthWeek packing + overflow", () => {
  // December 2026: Tue Dec 1 .. Thu Dec 31 -> 5 Monday–Sunday weeks (Nov 30 .. Jan 3)
  assert.equal(firstOfMonth("2026-12-15"), "2026-12-01")
  assert.equal(lastOfMonth("2026-12-15"), "2026-12-31")
  assert.equal(lastOfMonth("2024-02-10"), "2024-02-29")
  assert.equal(plusMonths("2026-01-31", 1), "2026-02-28")
  assert.equal(plusMonths("2026-12-02", 1), "2027-01-02")
  assert.equal(plusMonths("2026-01-15", -1), "2025-12-15")
  const decWeeks = monthWeeks("2026-12-02")
  assert.equal(decWeeks.length, 5)
  assert.deepEqual([decWeeks[0][0], decWeeks[4][6]], ["2026-11-30", "2027-01-03"])
  assert.deepEqual(rangeOf("month", "2026-12-02"), { from: "2026-11-30", to: "2027-01-03" })
  assert.equal(step("month", "2026-12-15", 1), "2027-01-01")
  assert.equal(step("month", "2026-12-15", -1), "2026-11-01")
  assert.equal(isoWeekNumber("2026-11-30"), 49)
  assert.equal(isoWeekNumber("2026-12-07"), 50)
  // November 2026 starts on Sunday -> spans 6 weeks (Oct 26 .. Dec 6)
  assert.equal(monthWeeks("2026-11-18").length, 6)

  // layoutMonthWeek: spanning bars occupy top rows per column; timed rows start immediately below them without overlap
  const week = daysOf("week", "2026-11-18") // Mon Nov 16 .. Sun Nov 22
  const span1 = allDay("2026-11-16", "2026-11-18", { id: "sp1" }) // cols 0..2, row 0
  const span2 = allDay("2026-11-17", "2026-11-19", { id: "sp2" }) // cols 1..3, row 1 (col 3 row 0 is free, but startRow must be 2!)
  const thu1 = ev(at(19, 10), at(19, 11), { id: "thu1" })
  const thu2 = ev(at(19, 14), at(19, 15), { id: "thu2" })
  const thu3 = ev(at(19, 16), at(19, 17), { id: "thu3" })
  const friEvents = [9, 10, 11, 14, 16].map((h, i) => ev(at(20, h), at(20, h + 1), { id: `fri${i}` }))
  const friGoal = todo({ kind: "goal", target_date: "2026-11-20", id: "g_fri" })

  const wk = layoutMonthWeek([span1, span2, thu1, thu2, thu3, ...friEvents], [friGoal], week, TZ, NOW)
  assert.equal(wk.bars.length, 2)
  assert.equal(wk.hasMore, true)
  // Mon (col 0): covered by sp1 (row 0) -> startRow 1
  assert.equal(wk.cells[0].startRow, 1)
  // Thu (col 3): covered by sp2 (row 1) -> startRow MUST be 2 (never collides with sp2!), fits 2 timed events + 1 hidden
  assert.equal(wk.cells[3].startRow, 2)
  assert.deepEqual(wk.cells[3].shown.map((x) => (x.kind === "event" ? x.e.id : x.mark.todo.id)), ["thu1", "thu2"])
  assert.equal(wk.cells[3].hidden, 1)
  // Fri (col 4): no spanning bar -> startRow 0, shows MONTH_CELL_MAX_ROWS (4) items, hides 1 timed + 1 goal = 2
  assert.equal(wk.cells[4].startRow, 0)
  assert.equal(wk.cells[4].shown.length, MONTH_CELL_MAX_ROWS)
  assert.equal(wk.cells[4].hidden, 2)
  assert.equal(wk.cells[4].allEvents.length, 5)
  assert.equal(wk.cells[4].allMarks.length, 1)

  // layoutMonth single-pass bucketing matches per-week layoutMonthWeek across multi-week spans, overnight timed, cancelled & marks
  const crossWeek = allDay("2026-11-20", "2026-11-25", { id: "cross_wk" })
  const overnight = ev(at(18, 22, 30), at(19, 1, 15), { id: "overnight" })
  const cancelled = ev(at(19, 12), at(19, 13), { id: "cancelled", status: "cancelled" })
  const outOfMonth = allDay("2026-09-01", "2026-09-03", { id: "outside" })
  const allMonthEvents = [span1, span2, crossWeek, overnight, cancelled, outOfMonth, thu1, thu2, thu3, ...friEvents]
  const allMonthTodos = [friGoal, todo({ due_date: "2026-11-16", id: "td_mon" }), todo({ due_date: "2026-11-19", id: "td_done", state: "done" })]
  const fullMonth = layoutMonth(allMonthEvents, allMonthTodos, "2026-11-18", TZ, NOW)
  const weekByWeek = monthWeeks("2026-11-18").map((w) => layoutMonthWeek(allMonthEvents, allMonthTodos, w, TZ, NOW))
  assert.deepEqual(fullMonth, weekByWeek)
  // Overnight timed event appears on both Wed Nov 18 and Thu Nov 19 without duplicating cancelled or out-of-month events
  const wk4 = fullMonth[3]
  assert.ok(wk4.cells[2].allEvents.some((e) => e.id === "overnight"))
  assert.ok(wk4.cells[3].allEvents.some((e) => e.id === "overnight"))
  assert.ok(!wk4.cells[3].allEvents.some((e) => e.id === "cancelled"))
})

test("layoutMonth splits multi-day bars cleanly across month, year, and midnight boundaries", () => {
  const leadCross = allDay("2026-10-29", "2026-11-03", { id: "lead_cross" })
  const trailCross = allDay("2026-11-28", "2026-12-02", { id: "trail_cross" })
  const exact48h = ev(at(16, 0), at(18, 0), { id: "exact_48h" })
  const nov = layoutMonth([leadCross, trailCross, exact48h], [], "2026-11-18", TZ, NOW)
  assert.equal(nov.length, 6)

  const barIn = (weekIdx, id) => nov[weekIdx].bars.find((b) => b.e.id === id)
  assert.deepEqual(
    [barIn(0, "lead_cross").startCol, barIn(0, "lead_cross").span, barIn(0, "lead_cross").cutStart, barIn(0, "lead_cross").cutEnd],
    [3, 4, false, true],
  )
  assert.deepEqual(
    [barIn(1, "lead_cross").startCol, barIn(1, "lead_cross").span, barIn(1, "lead_cross").cutStart, barIn(1, "lead_cross").cutEnd],
    [0, 2, true, false],
  )
  assert.deepEqual(
    [barIn(3, "exact_48h").startCol, barIn(3, "exact_48h").span, barIn(3, "exact_48h").cutStart, barIn(3, "exact_48h").cutEnd],
    [0, 2, false, false],
  )
  assert.deepEqual(
    [barIn(4, "trail_cross").startCol, barIn(4, "trail_cross").span, barIn(4, "trail_cross").cutStart, barIn(4, "trail_cross").cutEnd],
    [5, 2, false, true],
  )
  assert.deepEqual(
    [barIn(5, "trail_cross").startCol, barIn(5, "trail_cross").span, barIn(5, "trail_cross").cutStart, barIn(5, "trail_cross").cutEnd],
    [0, 3, true, false],
  )

  const crossYear = allDay("2026-12-30", "2027-01-02", { id: "cross_year" })
  const dec = layoutMonth([crossYear], [], "2026-12-15", TZ, NOW)
  assert.equal(dec.length, 5)
  const decBar = dec[4].bars.find((b) => b.e.id === "cross_year")
  assert.deepEqual([decBar.startCol, decBar.span, decBar.cutStart, decBar.cutEnd], [2, 4, false, false])
})

test("structured source status helpers detect paused and read-only without inspecting text", () => {
  assert.equal(isSourcePaused({ status: "paused" }), true)
  assert.equal(isSourcePaused({ status: "ok" }), false)
  assert.equal(isSourcePaused({ status: "error" }), false)

  assert.equal(isSourceReadOnly({ status: "paused" }), true)
  assert.equal(isSourceReadOnly({ status: "ok", read_only: true }), true)
  assert.equal(isSourceReadOnly({ status: "ok", read_only: false }), false)
  assert.equal(isSourceReadOnly({ status: "ok" }), false)

  assert.equal(
    lastSyncedAtOf([
      { status: "paused", last_synced_at: null, calendars: [{ synced_at: 1000 }, { synced_at: 5000, gone: true }] },
      { status: "paused", last_synced_at: 2500, calendars: [{ synced_at: 2200 }] },
    ]),
    2500,
  )
  assert.equal(lastSyncedAtOf([{ status: "paused", calendars: [{ synced_at: null }, { synced_at: 9999, gone: true }] }]), null)

  assert.equal(
    countLiveFailedCalendars([
      {
        status: "paused",
        calendars: [
          { enabled: true, gone: false, scope: "mine", sync_state: "error" },
          { enabled: true, gone: false, scope: "subscribed", sync_state: "error" },
        ],
      },
      {
        status: "ok",
        calendars: [
          { enabled: true, gone: false, scope: "mine", sync_state: "error" },
          { enabled: true, gone: false, scope: "subscribed", sync_state: "error" },
          { enabled: false, gone: false, scope: "mine", sync_state: "error" },
          { enabled: true, gone: true, scope: "mine", sync_state: "error" },
          { enabled: true, gone: false, scope: "person", sync_state: "error" },
          { enabled: true, gone: false, scope: "unassigned", sync_state: "error" },
          { enabled: true, gone: false, scope: "mine", sync_state: "ok" },
        ],
      },
      {
        status: "error",
        calendars: [
          { enabled: true, gone: false, scope: "subscribed", sync_state: "error" },
        ],
      },
    ]),
    3,
  )
})

test("calendar marks and day summary exclude Steve-assigned goals and steps", () => {
  const myTodo = todo({ id: "td_mine", due_date: "2026-11-18" })
  const myGoal = todo({ id: "g_mine", kind: "goal", target_date: "2026-11-18" })
  const steveStep = todo({ id: "td_steve", due_date: "2026-11-18", assignee: "steve" })
  const steveGoal = todo({ id: "g_steve", kind: "goal", target_date: "2026-11-18", assignee: "steve" })
  const all = [myTodo, myGoal, steveStep, steveGoal]

  const marks = marksOn(all, "2026-11-18", TZ, NOW)
  assert.deepEqual(
    marks.map((m) => m.todo.id),
    ["g_mine", "td_mine"],
  )

  const indexed = indexMarksByDay(all, "2026-11-18", "2026-11-19", TZ, NOW)
  assert.deepEqual(
    (indexed.get("2026-11-18") ?? []).map((m) => m.todo.id),
    ["g_mine", "td_mine"],
  )

  const summary = summarize([], all, "2026-11-18", TZ, NOW)
  assert.deepEqual(summary.dueToday.map((t) => t.id), ["td_mine"])
  assert.deepEqual(summary.goals.map((t) => t.id), ["g_mine"])
  assert.deepEqual(summary.overdue, [])
})
