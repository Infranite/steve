import test from "node:test"
import assert from "node:assert/strict"
import {
  buildTodayTimelineModel,
  CHAT_RIGHT_SELECTION_TTL_MS,
  computeVisibleActionCount,
  extractItemOrigin,
  extractItemPr,
  extractRecentActions,
  isChatTargetExpired,
  normalizeItemTimeline,
  readStoredChatTarget,
  readStoredChatTargetEntry,
  reconcileSelectedChatTarget,
  splitUnifiedDiffHunks,
  summarizeFoldedHunks,
  targetFromTodoRow,
  writeStoredChatTarget,
} from "../src/thread/chat-right-model.ts"

function memoryStorage() {
  const map = new Map()
  return {
    getItem: (k) => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => {
      map.set(k, v)
    },
    removeItem: (k) => {
      map.delete(k)
    },
  }
}

test("sessionStorage target persists within TTL and resets on expiry or corrupt JSON", () => {
  const storage = memoryStorage()
  const now = 1_760_000_000_000
  const row = {
    key: "item:ST-205",
    group: "running",
    entityKind: "item",
    entityId: "ST-205",
    itemId: "ST-205",
    sessionId: "sess_1",
    title: "Reconciliation timeout",
    note: "",
    projectId: "proj_ba",
    projectName: "billing-api",
    projectTag: "bi",
    sourceKind: "chat",
    href: "#/items/ST-205",
    harness: "claude",
    time: { kind: "minutes", count: 5 },
    dueUrgent: false,
    urgent: false,
    sortAt: now,
    priorityRank: 0,
  }
  const target = targetFromTodoRow(row)
  assert.equal(target.tab, "overview")
  const changed = { ...target, tab: "changes" }
  assert.equal(targetFromTodoRow(row, changed).tab, "changes")
  assert.equal(targetFromTodoRow({ ...row, key: "item:ST-206", entityId: "ST-206" }, changed).tab, "overview")

  writeStoredChatTarget(storage, "ws_1", changed, now)
  assert.deepEqual(readStoredChatTarget(storage, "ws_1", now + 60_000), changed)
  assert.equal(readStoredChatTarget(storage, "ws_2", now + 60_000), null)

  assert.equal(
    readStoredChatTarget(storage, "ws_1", now + CHAT_RIGHT_SELECTION_TTL_MS + 1),
    null,
  )

  storage.setItem("steve-chat-right-selection:ws_1", "{bad json")
  assert.equal(readStoredChatTarget(storage, "ws_1", now), null)

  // SecurityError on getItem + removeItem must not throw out of readStoredChatTarget
  const throwingStorage = {
    getItem: () => {
      throw new Error("SecurityError")
    },
    setItem: () => {
      throw new Error("SecurityError")
    },
    removeItem: () => {
      throw new Error("SecurityError")
    },
  }
  assert.equal(readStoredChatTarget(throwingStorage, "ws_1", now), null)

  // Idle row also carries itemId/sessionId for right rail overview + git lookup
  const idleTarget = targetFromTodoRow({ ...row, group: "idle" })
  assert.equal(idleTarget.itemId, "ST-205")
  assert.equal(idleTarget.sessionId, "sess_1")
})

test("reconcileSelectedChatTarget waits for ready/todosReady and drops stale targets afterward", () => {
  const todoTarget = {
    key: "todo:td_1",
    entityKind: "todo",
    entityId: "td_1",
    itemId: null,
    sessionId: null,
    tab: "overview",
  }
  // Not ready yet: keep target
  assert.deepEqual(
    reconcileSelectedChatTarget(todoTarget, {
      ready: false,
      todosReady: false,
      itemIds: new Set(),
      decisionIds: new Set(),
      todoIds: new Set(),
      sessionIds: new Set(),
    }),
    todoTarget,
  )
  // Store ready, but async todos not yet loaded: keep todo target
  assert.deepEqual(
    reconcileSelectedChatTarget(todoTarget, {
      ready: true,
      todosReady: false,
      itemIds: new Set(),
      decisionIds: new Set(),
      todoIds: new Set(),
      sessionIds: new Set(),
    }),
    todoTarget,
  )
  // Todos loaded and missing: clear to null
  assert.equal(
    reconcileSelectedChatTarget(todoTarget, {
      ready: true,
      todosReady: true,
      itemIds: new Set(),
      decisionIds: new Set(),
      todoIds: new Set(["td_other"]),
      sessionIds: new Set(),
    }),
    null,
  )
  // Closed/answered decision whose item is still alive stays valid
  const decWithItem = {
    key: "decision:dec_1",
    entityKind: "decision",
    entityId: "dec_1",
    itemId: "ST-201",
    sessionId: null,
    tab: "overview",
  }
  assert.deepEqual(
    reconcileSelectedChatTarget(decWithItem, {
      ready: true,
      todosReady: true,
      itemIds: new Set(["ST-201"]),
      decisionIds: new Set(),
      todoIds: new Set(),
      sessionIds: new Set(),
    }),
    decWithItem,
  )
})

test("normalizeItemTimeline, extractItemOrigin, extractItemPr, and extractRecentActions", () => {
  const tl = normalizeItemTimeline([
    ["sess", "sess_1"],
    ["me", "Investigate nightly job stall", "09:10", undefined, undefined, undefined, undefined, 11, 1000, "me", "origin"],
    ["sys", "Plan updated", "09:12", undefined, undefined, undefined, undefined, 12, 2000, "steve", "progress"],
    { id: 13, kind: "sys", text: "Queued run", ts: 3000 },
  ])
  assert.equal(tl.length, 3)
  assert.equal(tl[0].kind, "origin")

  const fromMsg = extractItemOrigin({
    originMsgId: "m_1",
    messages: [{ id: "m_1", author: "me", text: "Fix timeout in worker pool", created: 900 }],
    goals: ["Fallback goal"],
    timeline: tl,
  })
  assert.equal(fromMsg?.text, "Fix timeout in worker pool")

  const fromTl = extractItemOrigin({
    originMsgId: "missing",
    messages: [],
    goals: ["Fallback goal"],
    timeline: tl,
  })
  assert.equal(fromTl?.text, "Investigate nightly job stall")

  const pr = extractItemPr({
    outs: [
      ["doc", "Report", "docs/report.md", "art_1"],
      ["pr", "PR #218 · Concurrent page fetch", "https://github.com/acme/billing/pull/218", "art_2"],
    ],
    rel: { tone: "ok", outcome: "released", text: "Passed" },
  })
  assert.deepEqual(pr, {
    number: 218,
    title: "Concurrent page fetch",
    url: "https://github.com/acme/billing/pull/218",
    ciStatus: "passed",
    statusLabel: "Passed",
  })

  const evTool = (id, verb, target, add, del, live = 0) => [
    "tool",
    "edit",
    verb,
    target,
    "",
    live,
    add,
    del,
    0,
    "Edit",
    "",
    "",
    "",
    "",
    "",
    id,
  ]
  const actions = extractRecentActions([[evTool("t1", "Edited", "src/a.ts", 12, 3), evTool("t2", "Edited", "src/b.ts", 5, 1, 1)]])
  assert.equal(actions.length, 2)
  assert.equal(actions[0].id, "t2")
  assert.equal(actions[0].delta, "+5 \u22121")
  assert.equal(actions[0].live, true)

  assert.equal(computeVisibleActionCount(140, 20), 5)
  assert.equal(computeVisibleActionCount(420, 20) > computeVisibleActionCount(140, 20), true)
  assert.equal(computeVisibleActionCount(0, 10), 4)
})

test("splitUnifiedDiffHunks and summarizeFoldedHunks ignore preamble +/- headers", () => {
  const patch = [
    "diff --git a/src/worker.rs b/src/worker.rs",
    "index 1111111..2222222 100644",
    "--- a/src/worker.rs",
    "+++ b/src/worker.rs",
    "@@ -10,4 +10,5 @@ fn run() {",
    " line 1",
    "-old line",
    "+new line",
    "+added line",
    "@@ -42,3 +43,2 @@ fn stop() {",
    "-drop a",
    "-drop b",
    "@@ -80,2 +80,3 @@ fn finish() {",
    "+last add",
  ].join("\n")

  const hunks = splitUnifiedDiffHunks(patch)
  assert.equal(hunks.length, 3)
  assert.equal(hunks[0].added, 2)
  assert.equal(hunks[0].removed, 1)
  const summary = summarizeFoldedHunks(hunks.slice(1))
  assert.deepEqual(summary, { count: 2, added: 1, removed: 2 })
})

test("buildTodayTimelineModel renders past without strikethrough, now line, done pins, and tomorrow merge", () => {
  const tz = "Asia/Shanghai"
  const at = (dayOffset, h, m) => Date.UTC(2026, 11, 6 + dayOffset, h - 8, m, 0)
  const nowMs = at(0, 14, 20)

  const events = [
    {
      id: "ev_past",
      meeting_id: "m1",
      calendar: { id: "c1", name: "Work", scope: "mine" },
      title: "Morning Standup",
      all_day: false,
      start_ms: at(0, 9, 30),
      end_ms: at(0, 10, 0),
      start: "2026-12-06 09:30",
      end: "2026-12-06 10:00",
      status: "confirmed",
      busy_only: false,
      version: 1,
    },
    {
      id: "ev_cur",
      meeting_id: "m2",
      calendar: { id: "c1", name: "Work", scope: "mine" },
      title: "Architecture Sync",
      all_day: false,
      start_ms: at(0, 14, 0),
      end_ms: at(0, 15, 0),
      start: "2026-12-06 14:00",
      end: "2026-12-06 15:00",
      status: "confirmed",
      busy_only: false,
      version: 1,
    },
    {
      id: "ev_declined",
      meeting_id: "m3",
      calendar: { id: "c1", name: "Work", scope: "mine" },
      title: "Optional Declined",
      all_day: false,
      start_ms: at(0, 16, 0),
      end_ms: at(0, 17, 0),
      start: "2026-12-06 16:00",
      end: "2026-12-06 17:00",
      status: "confirmed",
      my_rsvp: "declined",
      busy_only: false,
      version: 1,
    },
    {
      id: "ev_tom",
      meeting_id: "m4",
      calendar: { id: "c1", name: "Work", scope: "mine" },
      title: "Release Review",
      all_day: false,
      start_ms: at(1, 10, 0),
      end_ms: at(1, 11, 0),
      start: "2026-12-07 10:00",
      end: "2026-12-07 11:00",
      status: "confirmed",
      busy_only: false,
      version: 1,
    },
  ]

  const todos = [
    {
      id: "td_tom",
      text: "Send hiring plan",
      state: "open",
      item_id: null,
      matter: null,
      due: null,
      due_quote: null,
      due_kind: "date",
      due_date: "2026-12-07",
      source: "you",
      writer: "u1",
      created: at(0, 8, 0),
      updated: at(0, 8, 0),
      closed: null,
      kind: "todo",
      parent: null,
      target_date: null,
      remind_at: null,
      snooze_until: null,
      block_event: null,
      pri: 1,
      star: true,
      recur: null,
      progress: null,
      sources: [],
      people: [],
    },
  ]

  const doneRows = [
    {
      key: "done:item:ST-190",
      group: "done",
      entityKind: "item",
      entityId: "ST-190",
      itemId: "ST-190",
      sessionId: null,
      title: "Fix idempotency key",
      note: "ST-190",
      projectId: null,
      projectName: null,
      projectTag: null,
      sourceKind: "chat",
      href: "#/items/ST-190",
      harness: null,
      time: { kind: "hm", at: at(0, 11, 15) },
      dueUrgent: false,
      urgent: false,
      sortAt: at(0, 11, 15),
      priorityRank: 0,
    },
    {
      key: "done:item:ST-191",
      group: "done",
      entityKind: "item",
      entityId: "ST-191",
      itemId: "ST-191",
      sessionId: null,
      title: "Update runbook",
      note: "ST-191",
      projectId: null,
      projectName: null,
      projectTag: null,
      sourceKind: "chat",
      href: "#/items/ST-191",
      harness: null,
      time: { kind: "hm", at: at(0, 11, 20) },
      dueUrgent: false,
      urgent: false,
      sortAt: at(0, 11, 20),
      priorityRank: 0,
    },
  ]

  const model = buildTodayTimelineModel({ events, todos, doneRows, nowMs, tz })
  assert.equal(model.todayDay, "2026-12-06")
  assert.equal(model.tomorrowDay, "2026-12-07")
  assert.equal(model.showNowLine, true)
  assert.equal(model.nowMinutes, 14 * 60 + 20)
  assert.equal(model.timedEvents.length, 2)
  assert.equal(model.timedEvents[0].status, "past")
  assert.equal(model.timedEvents[1].status, "current")
  assert.equal(model.doneMarkers.length, 2)
  assert.equal(model.doneMarkers[0].lane !== model.doneMarkers[1].lane, true)
  assert.equal(model.tomorrowEntries.length, 2)
  assert.equal(model.tomorrowEntries[0].kind, "meeting")
  assert.equal(model.tomorrowEntries[1].kind, "todo")
})

test("stored chat target entry & expiry tolerate missing or quota-failing sessionStorage", () => {
  const now = 1_760_000_000_000
  const target = {
    key: "item:ST-205",
    entityKind: "item",
    entityId: "ST-205",
    itemId: "ST-205",
    sessionId: "sess_1",
    tab: "overview",
  }

  assert.deepEqual(readStoredChatTargetEntry(null, "ws_c2", now), { target: null, savedAt: null })
  assert.equal(isChatTargetExpired(null, now), false)
  assert.equal(isChatTargetExpired(null, now + CHAT_RIGHT_SELECTION_TTL_MS * 10), false)
  assert.equal(isChatTargetExpired(now, now + 60_000), false)
  assert.equal(isChatTargetExpired(now, now + CHAT_RIGHT_SELECTION_TTL_MS), false)
  assert.equal(isChatTargetExpired(now, now + CHAT_RIGHT_SELECTION_TTL_MS + 1), true)

  const throwingStorage = {
    getItem: () => { throw new Error("SecurityError") },
    setItem: () => { throw new Error("QuotaExceededError") },
    removeItem: () => { throw new Error("SecurityError") },
  }
  assert.doesNotThrow(() => writeStoredChatTarget(throwingStorage, "ws_c2", target, now))
  assert.deepEqual(readStoredChatTargetEntry(throwingStorage, "ws_c2", now), { target: null, savedAt: null })

  const storage = memoryStorage()
  writeStoredChatTarget(storage, "ws_c2", target, now)
  assert.deepEqual(readStoredChatTargetEntry(storage, "ws_c2", now + 60_000), { target, savedAt: now })
  assert.deepEqual(readStoredChatTargetEntry(storage, "ws_c2", now + CHAT_RIGHT_SELECTION_TTL_MS + 1), {
    target: null,
    savedAt: null,
  })
})
