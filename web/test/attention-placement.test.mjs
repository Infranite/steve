import assert from "node:assert/strict"
import { test } from "node:test"
import { todayKeyIn } from "../src/calendar/model.ts"
import {
  AWAY_SUMMARY_MIN_GAP_MS,
  DECIDE_VISIBLE_MAX,
  DEFAULT_COLLAPSED_SLOT_KEYS,
  DONE_VISIBLE_MAX,
  MY_TODO_VISIBLE_MAX,
  TODAY_UPCOMING_COMPACT,
  TODAY_UPCOMING_MAX,
  countTomorrowItems,
  placement,
  sortSteveGoals,
} from "../src/thread/attention-placement.ts"
import { buildTodayChecklistModel } from "../src/thread/chat-right-model.ts"
import {
  buildChatTodoRows,
  DEFAULT_COLLAPSED_GROUPS,
  GROUP_VISIBLE_LIMIT,
} from "../src/thread/chat-todos-model.ts"

const MIN = 60_000
const HOUR = 60 * MIN
const DAY = 24 * HOUR

const VALID_SLOTS = new Set([
  "Left.Decide",
  "Left.Mine",
  "Left.Running",
  "Left.Idle",
  "Left.DoneToday",
  "Right.Overdue",
  "Right.Upcoming",
  "None",
])

function makeRng(seed = 0x1205_2026) {
  let s = seed >>> 0
  return () => {
    s = (Math.imul(1664525, s) + 1013904223) >>> 0
    return s / 0x1_0000_0000
  }
}

test("named placement constants match finalized #1205 specification", () => {
  assert.equal(DECIDE_VISIBLE_MAX, 3)
  assert.equal(MY_TODO_VISIBLE_MAX, 5)
  assert.equal(GROUP_VISIBLE_LIMIT, MY_TODO_VISIBLE_MAX)
  assert.equal(TODAY_UPCOMING_MAX, 6)
  assert.equal(TODAY_UPCOMING_COMPACT, 2)
  assert.equal(DONE_VISIBLE_MAX, 3)
  assert.equal(AWAY_SUMMARY_MIN_GAP_MS, 30 * 60 * 1000)
  assert.deepEqual([...DEFAULT_COLLAPSED_SLOT_KEYS], ["running", "idle", "done"])
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("running"), true)
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("idle"), true)
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("done"), true)
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("decide"), false)
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("todo"), false)
})

test("unit: date-only today todo lands in Right.Upcoming and overdue todo lands in Right.Overdue", () => {
  const tz = "Asia/Shanghai"
  const now = Date.UTC(2026, 11, 6, 10 - 8, 15, 0) // 2026-12-06 10:15 CST

  const baseTodo = {
    id: "td_u",
    text: "Check doc",
    state: "open",
    item_id: null,
    matter: null,
    due: null,
    due_quote: null,
    due_kind: "date",
    due_date: "2026-12-06",
    origin: { kind: "requested", by: "owner" },
    writer: "u1",
    created: now - HOUR,
    updated: now - HOUR,
    closed: null,
    kind: "todo",
    parent: null,
    target_date: null,
    remind_at: null,
    snooze_until: null,
    block_event: null,
    pri: 0,
    star: false,
    recur: null,
    progress: null,
    sources: [],
    people: [],
  }

  assert.equal(placement({ kind: "todo", todo: baseTodo }, now, tz), "Right.Upcoming")
  assert.equal(
    placement({ kind: "todo", todo: { ...baseTodo, due_date: "2026-12-05" } }, now, tz),
    "Right.Overdue",
  )
  assert.equal(
    placement(
      { kind: "todo", todo: { ...baseTodo, due_kind: null, due_date: null, remind_at: now + HOUR } },
      now,
      tz,
    ),
    "Right.Upcoming",
  )
  assert.equal(
    placement(
      { kind: "todo", todo: { ...baseTodo, due_date: "2026-12-08" } },
      now,
      tz,
    ),
    "Left.Mine",
  )
  assert.equal(
    placement(
      { kind: "todo", todo: { ...baseTodo, kind: "goal", due_date: "2026-12-06" } },
      now,
      tz,
    ),
    "Left.Mine",
  )
})

test("unit: checked todo moves to Left.DoneToday immediately and clears at 00:00 in owner timezone", () => {
  const ownerTz = "America/Los_Angeles" // UTC-8 in Dec
  // 2026-12-06 23:59:59 PST = 2026-12-07 07:59:59 UTC (note UTC/Asia/Shanghai are already Dec 7!)
  const beforeOwnerMidnight = Date.UTC(2026, 11, 7, 7, 59, 59)
  // 2026-12-07 00:00:00 PST = 2026-12-07 08:00:00 UTC
  const atOwnerMidnight = Date.UTC(2026, 11, 7, 8, 0, 0)
  // Checked at 2026-12-06 18:00:00 PST = 2026-12-07 02:00:00 UTC
  const checkedAt = Date.UTC(2026, 11, 7, 2, 0, 0)

  const doneTodo = {
    id: "td_done_tz",
    text: "Send update",
    state: "done",
    item_id: null,
    matter: null,
    due: null,
    due_quote: null,
    due_kind: null,
    due_date: null,
    origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } },
    writer: "steve",
    created: checkedAt - HOUR,
    updated: checkedAt,
    closed: checkedAt,
    kind: "todo",
    parent: null,
    target_date: null,
    remind_at: null,
    snooze_until: null,
    block_event: null,
    pri: 0,
    star: false,
    recur: null,
    progress: null,
    sources: [],
    people: [],
  }

  assert.equal(placement({ kind: "todo", todo: doneTodo }, beforeOwnerMidnight, ownerTz), "Left.DoneToday")
  assert.equal(placement({ kind: "todo", todo: doneTodo }, atOwnerMidnight, ownerTz), "None")
  // Same instant in Asia/Shanghai (already Dec 7 when checked at 02:00 UTC = 10:00 CST) -> still today at 15:59 CST
  assert.equal(placement({ kind: "todo", todo: doneTodo }, beforeOwnerMidnight, "Asia/Shanghai"), "Left.DoneToday")
  assert.equal(placement({ kind: "todo", todo: doneTodo }, Date.UTC(2026, 11, 7, 16, 0, 0), "Asia/Shanghai"), "None")
})

test("unit: item states surface stuck/failed/paused/blocked in Left.Decide while running/idle route cleanly", () => {
  const now = Date.UTC(2026, 11, 6, 6, 0, 0)
  const baseItem = { id: "ST-1", st: "run", phase: "active", progress: "", updated: now - 5 * MIN }

  assert.equal(placement({ kind: "item", item: baseItem, live: true }, now, "UTC"), "Left.Running")
  assert.equal(placement({ kind: "item", item: baseItem, live: false }, now, "UTC"), "Left.Idle")
  assert.equal(
    placement({ kind: "item", item: { ...baseItem, st: "fail" }, live: false }, now, "UTC"),
    "Left.Decide",
  )
  assert.equal(
    placement({ kind: "item", item: { ...baseItem, st: "pause" }, live: false }, now, "UTC"),
    "Left.Decide",
  )
  assert.equal(
    placement({ kind: "item", item: { ...baseItem, st: "block" }, live: false }, now, "UTC"),
    "Left.Decide",
  )
  assert.equal(
    placement({ kind: "item", item: { ...baseItem, st: "wait" }, live: false }, now, "UTC"),
    "Left.Decide",
  )
  assert.equal(
    placement({ kind: "item", item: { ...baseItem, st: "prop" }, live: false }, now, "UTC"),
    "Left.Decide",
  )
  // Item already covered by an open decision does not render a duplicate row
  assert.equal(
    placement({ kind: "item", item: { ...baseItem, st: "fail" }, live: false, hasOpenDecision: true }, now, "UTC"),
    "None",
  )
})

test("property: every randomly generated thing maps to at most one slot, omits ended meetings, and hides prior-day closures", () => {
  const rng = makeRng()
  const tzPool = ["Asia/Shanghai", "UTC", "America/Los_Angeles", "Pacific/Auckland"]
  const nowPool = [
    Date.UTC(2026, 11, 6, 6, 30, 0),
    Date.UTC(2026, 11, 6, 8, 5, 0),
    Date.UTC(2026, 11, 6, 15, 55, 0),
    Date.UTC(2026, 11, 6, 23, 55, 0),
    Date.UTC(2026, 11, 7, 0, 5, 0),
  ]

  for (let round = 0; round < 60; round++) {
    const tz = tzPool[round % tzPool.length]
    const now = nowPool[Math.floor(round / tzPool.length) % nowPool.length]
    const today = todayKeyIn(now, tz)
    const decisions = []
    const events = []
    const todos = []
    const items = []
    const sessions = []

    const dayChoices = [
      todayKeyIn(now - 2 * DAY, tz),
      todayKeyIn(now - DAY, tz),
      today,
      todayKeyIn(now + DAY, tz),
      todayKeyIn(now + 4 * DAY, tz),
      null,
    ]
    for (let i = 0; i < 6; i++) {
      const allDay = rng() < 0.15
      const startMs = now + (Math.floor(rng() * 36) - 6) * HOUR
      const endMs = allDay ? startMs + DAY : startMs + HOUR
      events.push({
        id: `ev_${round}_${i}`,
        meeting_id: `m_${i}`,
        calendar: {
          id: "c1",
          name: "Cal",
          scope: rng() < 0.2 ? "subscribed" : "mine",
        },
        title: `Meeting ${i}`,
        all_day: allDay,
        start_ms: startMs,
        end_ms: endMs,
        start: allDay ? todayKeyIn(startMs, tz) : "",
        end: null,
        status: rng() < 0.15 ? "cancelled" : "confirmed",
        busy_only: false,
        version: 1,
        my_rsvp: rng() < 0.15 ? "declined" : "accepted",
      })
    }

    for (let i = 0; i < 12; i++) {
      const stPool = ["open", "open", "open", "done", "dropped", "handed"]
      const state = stPool[Math.floor(rng() * stPool.length)]
      const dd = dayChoices[Math.floor(rng() * dayChoices.length)]
      const useMoment = rng() < 0.5 && dd != null
      const momentMs = dd
        ? Date.parse(`${dd}T12:00:00Z`) + (Math.floor(rng() * 19) - 9) * HOUR
        : null
      const closedDayOffset = rng() < 0.5 ? 0 : -1
      const closedAt = state === "done" ? now + closedDayOffset * DAY - 2 * MIN : null
      todos.push({
        id: `td_${round}_${i}`,
        text: `Todo ${i}`,
        state,
        item_id: null,
        matter: null,
        due: useMoment ? momentMs : null,
        due_quote: null,
        due_kind: useMoment ? "time" : dd ? "date" : null,
        due_date: useMoment ? null : dd,
        origin: rng() < 0.5
          ? { kind: "inferred", source: { kind: "github_repo", connection_id: "c1", repo_id: "r1", repo_full_name: "acme/widget", event_type: "review_requested" } }
          : { kind: "requested", by: "owner" },
        writer: "u1",
        created: now - 3 * HOUR,
        updated: closedAt ?? now - HOUR,
        closed: closedAt,
        kind: rng() < 0.2 ? "goal" : "todo",
        parent: null,
        target_date: null,
        remind_at: rng() < 0.15 ? now + HOUR : null,
        snooze_until: rng() < 0.15 ? now + 2 * HOUR : null,
        block_event: null,
        pri: Math.floor(rng() * 3),
        star: rng() < 0.2,
        recur: null,
        progress: { done: 1, open: 2, dropped: 0, total: 3, pct: 33 },
        sources: [],
        people: [],
      })
    }

    for (let i = 0; i < 8; i++) {
      const stVals = ["run", "wait", "pause", "block", "fail", "prop", "done", "drop"]
      const st = stVals[Math.floor(rng() * stVals.length)]
      const closedYesterday = st === "done" && rng() < 0.5
      items.push({
        id: `ST-${round}-${i}`,
        t: `Item ${i}`,
        b: "steve",
        st,
        phase: st === "done" ? "closed" : "active",
        source: "chat",
        project: null,
        progress: "",
        arch: rng() < 0.1,
        snoozeUntil: rng() < 0.1 ? now + HOUR : undefined,
        waits: st === "wait" ? [{ q: "Need answer" }] : [],
        created: now - 2 * DAY,
        updated: closedYesterday ? now - DAY : now - 2 * MIN,
      })
    }

    for (let i = 0; i < 4; i++) {
      const linkedItem = items[i % items.length]
      decisions.push({
        id: `dec_${round}_${i}`,
        ws: "ws_1",
        kind: rng() < 0.2 ? "confirm" : "ask",
        subject_type: rng() < 0.2 ? "mem" : "item",
        subject_id: linkedItem.id,
        item_id: rng() < 0.6 ? linkedItem.id : null,
        session_id: null,
        question: { kind: "raw", text: `Q ${i}` },
        draft: "",
        options: [],
        status: rng() < 0.2 ? "resolved" : "open",
        result: null,
        requested_by: "steve",
        created: now - MIN,
        resolved: null,
        undo_until: null,
        space_id: null,
        tier: rng() < 0.2 ? "folded" : "decide",
        folded: null,
        revision: 1,
      })
    }

    for (let i = 0; i < 4; i++) {
      sessions.push({
        id: `sess_${round}_${i}`,
        ws: "ws_1",
        no: i + 1,
        item_id: rng() < 0.5 ? items[0].id : null,
        cwd: "",
        title: `Sess ${i}`,
        status: rng() < 0.5 ? "running" : "idle",
        created: now - 20 * MIN,
        updated: now - MIN,
        readonly: false,
        busy: false,
        queued: 0,
      })
    }

    // 1. Assert direct placement() invariants on every single entity
    for (const ev of events) {
      const s = placement({ kind: "meeting", event: ev }, now, tz)
      assert.ok(VALID_SLOTS.has(s))
      if (!ev.all_day && ev.end_ms <= now) {
        assert.notEqual(s, "Right.Upcoming", "ended meeting must not land in Right.Upcoming")
      }
    }
    for (const td of todos) {
      const s = placement({ kind: "todo", todo: td }, now, tz)
      assert.ok(VALID_SLOTS.has(s))
      const closedAt = td.closed ?? td.updated
      if (td.state === "done" && todayKeyIn(closedAt, tz) !== today) {
        assert.equal(s, "None", "prior-day completed todo must not land in any slot")
      }
    }
    for (const it of items) {
      const s = placement({ kind: "item", item: it, live: it.st === "run" }, now, tz)
      assert.ok(VALID_SLOTS.has(s))
      if (it.st === "done" && todayKeyIn(it.updated, tz) !== today) {
        assert.equal(s, "None", "prior-day closed item must not land in any slot")
      }
    }

    // 2. Assert global single-slot uniqueness across Left + Right derived UI models
    const left = buildChatTodoRows({ decisions, items, sessions, todos, projects: [], bots: {}, now, tz })
    const right = buildTodayChecklistModel({ events, todos, nowMs: now, tz })

    const seenKeys = new Map()
    const record = (slotName, key) => {
      assert.equal(seenKeys.has(key), false, `${key} appeared twice (${seenKeys.get(key)} and ${slotName})`)
      seenKeys.set(key, slotName)
    }
    for (const r of left.decide) record("Left.Decide", `${r.entityKind}:${r.entityId}`)
    for (const r of left.todo) record("Left.Mine", `${r.entityKind}:${r.entityId}`)
    for (const r of left.running) record("Left.Running", `${r.entityKind}:${r.entityId}`)
    for (const r of left.idle) record("Left.Idle", `${r.entityKind}:${r.entityId}`)
    for (const r of left.doneToday) record("Left.DoneToday", `${r.entityKind}:${r.entityId}`)
    for (const r of right.overdue) record("Right.Overdue", `${r.kind}:${r.entityId}`)
    for (const r of right.upcoming) record("Right.Upcoming", `${r.kind}:${r.entityId}`)
  }
})

test("countTomorrowItems counts only tomorrow's valid meetings and open non-snoozed todos", () => {
  const tz = "Asia/Shanghai"
  const nowMs = Date.UTC(2026, 11, 6, 10 - 8, 0, 0)
  const tomorrowMs = Date.UTC(2026, 11, 7, 10 - 8, 0, 0)
  const count = countTomorrowItems({
    nowMs,
    tz,
    events: [
      {
        id: "ev1",
        meeting_id: "m1",
        calendar: { id: "c1", name: "Work", scope: "mine" },
        title: "Tomorrow Sync",
        all_day: false,
        start_ms: tomorrowMs,
        end_ms: tomorrowMs + HOUR,
        start: "2026-12-07 10:00",
        end: "2026-12-07 11:00",
        status: "confirmed",
        busy_only: false,
        version: 1,
      },
      {
        id: "ev_declined",
        meeting_id: "m2",
        calendar: { id: "c1", name: "Work", scope: "mine" },
        title: "Declined",
        all_day: false,
        start_ms: tomorrowMs,
        end_ms: tomorrowMs + HOUR,
        start: "",
        end: null,
        status: "confirmed",
        busy_only: false,
        my_rsvp: "declined",
        version: 1,
      },
    ],
    todos: [
      {
        id: "td1",
        text: "Tomorrow due",
        state: "open",
        item_id: null,
        matter: null,
        due: null,
        due_quote: null,
        due_kind: "date",
        due_date: "2026-12-07",
        origin: { kind: "requested", by: "owner" },
        writer: "u1",
        created: nowMs,
        updated: nowMs,
        closed: null,
        kind: "todo",
        parent: null,
        target_date: null,
        remind_at: null,
        snooze_until: null,
        block_event: null,
        pri: 0,
        star: false,
        recur: null,
        progress: null,
        sources: [],
        people: [],
      },
      {
        id: "td_snoozed",
        text: "Snoozed tomorrow",
        state: "open",
        item_id: null,
        matter: null,
        due: null,
        due_quote: null,
        due_kind: "date",
        due_date: "2026-12-07",
        origin: { kind: "requested", by: "owner" },
        writer: "u1",
        created: nowMs,
        updated: nowMs,
        closed: null,
        kind: "todo",
        parent: null,
        target_date: null,
        remind_at: null,
        snooze_until: tomorrowMs,
        block_event: null,
        pri: 0,
        star: false,
        recur: null,
        progress: null,
        sources: [],
        people: [],
      },
    ],
  })
  assert.equal(count, 2)
})

test("placement and sortSteveGoals isolate Steve goals into Left.Running exceptions-first", () => {
  const nowMs = Date.UTC(2026, 11, 6, 1, 41, 0)
  const baseTd = {
    item_id: null,
    matter: null,
    due: null,
    due_quote: null,
    due_kind: null,
    due_date: "2026-12-06",
    origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } },
    writer: "steve",
    created: nowMs - HOUR,
    updated: nowMs - MIN,
    closed: null,
    parent: null,
    target_date: null,
    remind_at: null,
    snooze_until: null,
    block_event: null,
    pri: 0,
    star: false,
    recur: null,
    progress: null,
    sources: [],
    people: [],
  }
  const steveGoal = { ...baseTd, id: "g_steve", text: "Ship P2", kind: "goal", state: "open", assignee: "steve" }
  const steveStep = { ...baseTd, id: "s_1", text: "Wait for CI", kind: "todo", state: "open", assignee: "steve", parent: { id: "g_steve", text: "Ship P2" } }
  const derivedOwnerTodo = { ...baseTd, id: "td_owner", text: "Review PR", kind: "todo", state: "open", assignee: "owner", due_date: null }
  const closedSteveGoal = { ...steveGoal, id: "g_closed", state: "done", closed: nowMs - MIN }

  assert.equal(placement({ kind: "todo", todo: steveGoal }, nowMs, "Asia/Shanghai"), "Left.Running")
  assert.equal(placement({ kind: "todo", todo: steveStep }, nowMs, "Asia/Shanghai"), "None")
  assert.equal(placement({ kind: "todo", todo: closedSteveGoal }, nowMs, "Asia/Shanghai"), "None")
  assert.equal(placement({ kind: "todo", todo: derivedOwnerTodo }, nowMs, "Asia/Shanghai"), "Left.Mine")
  assert.equal(countTomorrowItems({ events: [], todos: [{ ...steveGoal, kind: "todo", due_date: "2026-12-07" }], nowMs, tz: "Asia/Shanghai" }), 0)

  const summary = (goal_id, opts) => ({
    goal_id,
    done_steps: 0,
    total_steps: 1,
    needs_owner_count: 0,
    stuck_count: 0,
    cancelled_count: 0,
    top_state: { state: "running" },
    steps: [],
    ...opts,
  })
  const ordered = sortSteveGoals([
    { ...steveGoal, id: "g_active", updated: nowMs, goal_summary: summary("g_active", {}) },
    { ...steveGoal, id: "g_cancelled", updated: nowMs - 10, goal_summary: summary("g_cancelled", { cancelled_count: 1 }) },
    { ...steveGoal, id: "g_needs", updated: nowMs - 20, goal_summary: summary("g_needs", { needs_owner_count: 1 }) },
    { ...steveGoal, id: "g_stuck", updated: nowMs - 30, goal_summary: summary("g_stuck", { stuck_count: 1 }) },
  ])
  assert.deepEqual(ordered.map((x) => x.id), ["g_stuck", "g_needs", "g_cancelled", "g_active"])
})
