import test from "node:test"
import assert from "node:assert/strict"
import * as chatRightModel from "../src/thread/chat-right-model.ts"
import {
  buildTodayTimelineModel,
  CHAT_RIGHT_SELECTION_TTL_MS,
  computeVisibleActionCount,
  extractItemOrigin,
  extractRecentActions,
  isChatTargetExpired,
  normalizeItemTimeline,
  partitionItemOutputs,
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

test("normalizeItemTimeline, extractItemOrigin, partitionItemOutputs, and extractRecentActions", () => {
  const tl = normalizeItemTimeline([
    ["sess", "sess_1"],
    ["me", "Investigate nightly job stall", "09:10", undefined, undefined, undefined, undefined, 11, 1000, "me", "me"],
    ["sys", "Plan updated", "09:12", undefined, undefined, undefined, undefined, 12, 2000, "steve", "progress"],
  ])
  assert.equal(tl.length, 2)
  assert.equal(tl[0].kind, "me")

  const fromMsg = extractItemOrigin({
    originMsgId: "m_1",
    messages: [{ id: "m_1", k: "me", t: "Fix timeout in worker pool", created: 900 }],
  })
  assert.deepEqual(fromMsg, { text: "Fix timeout in worker pool", author: "me", created: 900 })

  const missingMsg = extractItemOrigin({
    originMsgId: "missing",
    messages: [],
  })
  assert.equal(missingMsg, null)

  const partitioned = partitionItemOutputs({
    outs: [
      ["doc", "Report", "docs/report.md", "art_1"],
      ["pr", "PR #218 · Concurrent page fetch", "https://github.com/acme/billing/pull/218", "art_2"],
    ],
    rel: { tone: "ok", outcome: "released", text: "Passed" },
  })
  assert.deepEqual(partitioned.prs, [
    {
      id: "art_2",
      title: "PR #218 · Concurrent page fetch",
      url: "https://github.com/acme/billing/pull/218",
    },
  ])
  assert.deepEqual(partitioned.release, { tone: "ok", label: "Passed" })
  assert.equal(partitioned.others.length, 1)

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
  assert.equal(model.doneMarkers.length, 1)
  assert.equal(model.totalDoneCount, 2)
  assert.deepEqual(
    model.doneMarkers[0].entries.map((e) => e.key),
    ["done:item:ST-190", "done:item:ST-191"],
  )
  assert.ok(model.doneMarkers[0].bottomPx > model.doneMarkers[0].topPx)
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

test("M1: PR output preserves real release label/tone without fabricating CI status", () => {
  const fn = chatRightModel.partitionItemOutputs
  assert.equal(typeof fn, "function", "partitionItemOutputs must exist to separate PR outputs and release state")
  const res = fn({
    outs: [["pr", "Concurrent page fetch", "https://github.com/acme/billing/pull/218", "art_pr_218"]],
    rel: { tone: "ok", outcome: "released", text: "已发布" },
  })
  assert.equal(res.prs.length, 1)
  assert.equal("ciStatus" in res.prs[0], false)
  assert.deepEqual(res.release, { tone: "ok", label: "已发布" })

  const failed = fn({
    outs: [["pr", "Retry PR", "https://github.com/acme/billing/pull/219", "art_pr_219"]],
    rel: { tone: "fail", outcome: "not_released", text: "未发布：测试未完成" },
  })
  assert.deepEqual(failed.release, { tone: "fail", label: "未发布：测试未完成" })
})

test("M2: PR outputs block unsafe URLs, never fabricate PR #0, and keep every PR artifact", () => {
  const fn = chatRightModel.partitionItemOutputs
  assert.equal(typeof fn, "function", "partitionItemOutputs must exist for multi-PR & safe URL handling")
  const res = fn({
    outs: [
      ["pr", "Update docs", "javascript:alert(1)", "art_bad"],
      ["pr", "PR #10 old", "https://github.com/a/b/pull/10", "art_10"],
      ["pr", "PR #11 new", "https://github.com/a/b/pull/11", "art_11"],
      ["report", "Bench report", "docs/bench.md", "art_doc"],
    ],
    rel: null,
  })
  assert.deepEqual(
    res.prs.map((p) => ({ id: p.id, title: p.title, url: p.url })),
    [
      { id: "art_bad", title: "Update docs", url: null },
      { id: "art_10", title: "PR #10 old", url: "https://github.com/a/b/pull/10" },
      { id: "art_11", title: "PR #11 new", url: "https://github.com/a/b/pull/11" },
    ],
  )
  assert.equal("number" in res.prs[0], false)
  assert.equal(res.others.length, 1)
  assert.equal(res.others[0][3], "art_doc")
})

test("M3: PR classification ignores URL/title regexes", () => {
  const fn = chatRightModel.partitionItemOutputs
  assert.equal(typeof fn, "function", "partitionItemOutputs must rely solely on kind === 'pr'")
  const res = fn({
    outs: [
      ["pr", "Fix timeout (fixes #123)", "https://gitlab.internal/team/repo/-/merge_requests/42", "art_gl"],
      ["doc", "Reference PR thread", "https://github.com/acme/repo/pull/99", "art_ref"],
    ],
    rel: null,
  })
  assert.deepEqual(res.prs, [
    {
      id: "art_gl",
      title: "Fix timeout (fixes #123)",
      url: "https://gitlab.internal/team/repo/-/merge_requests/42",
    },
  ])
  assert.equal(res.others.length, 1)
  assert.equal(res.others[0][3], "art_ref")
})

test("M3: extractItemOrigin uses strictly structured origin_msg and never falls back to goals or timeline", () => {
  const tl = [
    { id: 1, kind: "origin", text: "Fake timeline origin", ts: 1000 },
    { id: 2, kind: "goal", text: "Fake timeline goal", ts: 2000 },
    { id: 3, kind: "me", text: "User follow-up", ts: 3000 },
  ]
  const missing = extractItemOrigin({
    originMsgId: "missing",
    messages: [],
    goals: ["Should not fall back to goal"],
    timeline: tl,
  })
  assert.equal(missing, null, "missing origin_msg must return null instead of goals/timeline fallback")

  const noOriginId = extractItemOrigin({
    originMsgId: null,
    messages: [{ id: "m_1", k: "me", t: "Unrelated message", created: 900 }],
    goals: ["Should not fall back to goal"],
    timeline: tl,
  })
  assert.equal(noOriginId, null, "null originMsgId must return null")

  const matched = extractItemOrigin({
    originMsgId: "m_1",
    messages: [{ id: "m_1", k: "me", t: "昨晚对账任务又超时了", created: 900 }],
  })
  assert.deepEqual(matched, { text: "昨晚对账任务又超时了", author: "me", created: 900 })
})

test("M3: normalizeItemTimeline accepts only Item.tl tuples and extractRecentActions filters dispatch JSON", () => {
  const tl = normalizeItemTimeline([
    ["sess", "sess_1"],
    ["reply", { text: "ok" }],
    ["me", "补充限流配置", "09:10", undefined, undefined, undefined, undefined, 11, 1000, "me", "me"],
    ["dispatch", '{"kind":"queued"}', "09:11", undefined, undefined, undefined, undefined, 12, 1500, "steve", "dispatch"],
    ["sys", "目标更新为 v2", "09:12", undefined, undefined, undefined, undefined, 13, 2000, "steve", "progress"],
    { id: 14, kind: "sys", text: "Legacy object shape", ts: 3000 },
  ])
  assert.deepEqual(
    tl.map((e) => ({ id: e.id, kind: e.kind, text: e.text })),
    [
      { id: 11, kind: "me", text: "补充限流配置" },
      { id: 12, kind: "dispatch", text: '{"kind":"queued"}' },
      { id: 13, kind: "progress", text: "目标更新为 v2" },
    ],
  )

  const actions = extractRecentActions([], [
    ...tl,
    { id: 15, kind: "fail", text: "Should not rely on nonexistent fail kind", ts: 2500 },
  ])
  assert.equal(actions.some((a) => a.kind === "dispatch"), false, "dispatch JSON payload must be excluded")
  assert.equal(actions.some((a) => a.kind === "fail"), false, "non-Hub timeline kinds must be excluded")
  assert.deepEqual(
    actions.map((a) => ({ id: a.id, kind: a.kind, source: a.source, failed: a.failed })),
    [
      { id: "13", kind: "progress", source: "timeline", failed: false },
      { id: "11", kind: "me", source: "timeline", failed: false },
    ],
  )
})

function makeDoneRow(no, h, m, title = `Item #${no}`, analysisReport = undefined) {
  const at = Date.UTC(2026, 11, 6, h - 8, m, 0)
  return {
    key: `done:item:ST-${no}`,
    group: "done",
    entityKind: "item",
    entityId: `ST-${no}`,
    itemId: `ST-${no}`,
    sessionId: null,
    title,
    note: `ST-${no}`,
    projectId: null,
    projectName: null,
    projectTag: null,
    sourceKind: "chat",
    href: `#/items/ST-${no}`,
    harness: null,
    time: { kind: "hm", at },
    dueUrgent: false,
    urgent: false,
    sortAt: at,
    priorityRank: 0,
    ...(analysisReport ? { analysisReport } : {}),
  }
}

function assertMarkersNeverOverlap(model, label) {
  const gridHeightPx = (model.endHour - model.startHour) * chatRightModel.TIMELINE_HOUR_HEIGHT_PX
  for (let i = 0; i < model.doneMarkers.length; i += 1) {
    const cur = model.doneMarkers[i]
    assert.ok(cur.topPx >= 0, `${label}: marker ${cur.key} topPx ${cur.topPx} < 0`)
    assert.ok(cur.bottomPx <= gridHeightPx, `${label}: marker ${cur.key} bottomPx ${cur.bottomPx} > gridHeight ${gridHeightPx}`)
    if (i > 0) {
      const prev = model.doneMarkers[i - 1]
      const gap = cur.topPx - prev.bottomPx
      assert.ok(
        gap >= chatRightModel.DONE_MARKER_VERTICAL_GAP_PX - 1e-6,
        `${label}: overlap between ${prev.key} (bottom=${prev.bottomPx}) and ${cur.key} (top=${cur.topPx}), gap=${gap}`,
      )
    }
  }
}

test("today timeline derives spacing from marker height and prevents overlap across dense hours and evening edge", () => {
  const tz = "Asia/Shanghai"
  const nowMs = Date.UTC(2026, 11, 6, 18 - 8, 30, 0)
  const expectedMinGap = Math.ceil(
    (chatRightModel.DONE_MARKER_HEIGHT_PX + chatRightModel.DONE_MARKER_VERTICAL_GAP_PX) /
      (chatRightModel.TIMELINE_HOUR_HEIGHT_PX / 60),
  )
  assert.equal(chatRightModel.DONE_MARKER_MIN_GAP_MIN, expectedMinGap)

  // 3 items in one hour (all analysis reports -> counted under totalReportCount, not totalDoneCount)
  const threeInHour = [
    makeDoneRow(1, 9, 5, "PR 评审 #1", { kind: "pr_review", state: "available" }),
    makeDoneRow(2, 9, 18, "PR 评审 #2", { kind: "pr_review", state: "available" }),
    makeDoneRow(3, 9, 35, "PR 评审 #3", { kind: "pr_review", state: "done", url: "https://github.com/acme/demo/pull/3#issuecomment-1" }),
  ]
  const m3 = buildTodayTimelineModel({ events: [], todos: [], doneRows: threeInHour, nowMs, tz })
  assert.equal(m3.totalDoneCount, 0)
  assert.equal(m3.totalReportCount, 3)
  assert.deepEqual(m3.doneMarkers.flatMap((m) => m.entries.map((e) => e.key)), threeInHour.map((r) => r.key))
  assertMarkersNeverOverlap(m3, "3-in-hour")

  // 5 items in one hour
  const fiveInHour = [
    makeDoneRow(11, 12, 2),
    makeDoneRow(12, 12, 10),
    makeDoneRow(13, 12, 19),
    makeDoneRow(14, 12, 31),
    makeDoneRow(15, 12, 48),
  ]
  const m5 = buildTodayTimelineModel({ events: [], todos: [], doneRows: fiveInHour, nowMs, tz })
  assert.equal(m5.totalDoneCount, 5)
  assert.equal(m5.totalReportCount, 0)
  assert.deepEqual(m5.doneMarkers.flatMap((m) => m.entries.map((e) => e.key)), fiveInHour.map((r) => r.key))
  assertMarkersNeverOverlap(m5, "5-in-hour")

  // Several consecutive items after 18:00 (including past default endHour clamp edge)
  const evening = [
    makeDoneRow(21, 18, 5),
    makeDoneRow(22, 18, 15),
    makeDoneRow(23, 18, 28),
    makeDoneRow(24, 18, 45),
    makeDoneRow(25, 18, 58),
    makeDoneRow(26, 19, 20),
  ]
  const mEve = buildTodayTimelineModel({ events: [], todos: [], doneRows: evening, nowMs, tz })
  assert.equal(mEve.totalDoneCount, 6)
  assert.deepEqual(mEve.doneMarkers.flatMap((m) => m.entries.map((e) => e.key)), evening.map((r) => r.key))
  assertMarkersNeverOverlap(mEve, "after-18:00")

  // Well-spaced items remain standalone single markers without clustering
  const spaced = [
    makeDoneRow(31, 9, 30),
    makeDoneRow(32, 11, 0),
    makeDoneRow(33, 14, 0),
  ]
  const mSpaced = buildTodayTimelineModel({ events: [], todos: [], doneRows: spaced, nowMs, tz })
  assert.equal(mSpaced.totalDoneCount, 3)
  assert.equal(mSpaced.doneMarkers.length, 3)
  assert.deepEqual(mSpaced.doneMarkers.map((m) => m.key), spaced.map((r) => r.key))
  assertMarkersNeverOverlap(mSpaced, "well-spaced")
})

test("today timeline handles short min-height meetings, cols=2 clusters, stable cluster keys, and separate report counts", () => {
  const tz = "Asia/Shanghai"
  const nowMs = Date.UTC(2026, 11, 6, 18 - 8, 30, 0)
  const ev = (id, sh, sm, eh, em) => ({
    id,
    meeting_id: id,
    calendar: { id: "cal_work", name: "Work", scope: "mine", color: "#3b82f6" },
    title: id,
    all_day: false,
    start_ms: Date.UTC(2026, 11, 6, sh - 8, sm, 0),
    end_ms: Date.UTC(2026, 11, 6, eh - 8, em, 0),
    status: "confirmed",
    busy_only: false,
    location: "",
  })

  // Short 15-min meeting (13:00-13:15, visually 22px tall -> down to 13:33) near 13:42 marker (top 13:24)
  // AND two cols=2 meetings (10:00-11:00 and 10:00-10:30) where only the first reaches 10:45 marker
  const rows = [
    makeDoneRow(50, 10, 45, "PR 评审 #50", { kind: "pr_review", state: "available" }),
    makeDoneRow(51, 13, 42, "补齐核对清单"),
    makeDoneRow(52, 16, 10, "Cluster one"),
    makeDoneRow(53, 16, 20, "Cluster two"),
  ]
  const events = [
    ev("ev_col_long", 10, 0, 11, 0),
    ev("ev_col_short", 10, 0, 10, 30),
    ev("ev_short_15", 13, 0, 13, 15),
  ]

  const m = buildTodayTimelineModel({ events, todos: [], doneRows: rows, nowMs, tz })
  assert.equal(m.totalDoneCount, 3, "ordinary done count must exclude analysis reports")
  assert.equal(m.totalReportCount, 1, "report count must track analysis reports separately")

  const mShort = m.doneMarkers.find((x) => x.key === "done:item:ST-51")
  assert.equal(mShort?.hasEventNear, true, "short 13:00-13:15 min-height meeting must mark 13:42 marker as hasEventNear")
  assert.equal(mShort?.layout, "half", "marker beside single-column meeting must use half layout")

  const mCompact = m.doneMarkers.find((x) => x.key === "done:item:ST-50")
  assert.equal(mCompact?.hasEventNear, true)
  assert.equal(mCompact?.layout, "compact", "marker beside cols=2 meetings must collapse to compact icon+time layout")

  const evColShort = m.timedEvents.find((x) => x.id === "ev_col_short")
  const evColLong = m.timedEvents.find((x) => x.id === "ev_col_long")
  assert.equal(evColLong?.besideMarker, true, "10:00-11:00 must share row beside 10:45 marker")
  assert.equal(evColLong?.markerReserve, "compact", "cols=2 meeting beside marker must reserve compact marker width")
  assert.equal(evColShort?.besideMarker, true, "sibling cols=2 event in same overlap group must share tracked width cleanly")
  assert.equal(evColShort?.markerReserve, "compact", "sibling cols=2 event must also use compact marker reserve")
  assert.equal(
    m.timedEvents.find((x) => x.id === "ev_short_15")?.markerReserve,
    "half",
    "single-column meeting sharing row with marker must use half reserve",
  )

  const cluster = m.doneMarkers.find((x) => x.entries.length === 2)
  assert.equal(cluster?.layout, "full", "standalone cluster must use full layout")
  const mGrown = buildTodayTimelineModel({
    events,
    todos: [],
    doneRows: [...rows, makeDoneRow(54, 16, 28, "Cluster three")],
    nowMs,
    tz,
  })
  const grownCluster = mGrown.doneMarkers.find((x) => x.entries.length === 3)
  assert.equal(cluster?.key, grownCluster?.key, "cluster key must stay stable when count grows")
})
