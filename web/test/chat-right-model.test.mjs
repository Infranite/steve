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
  targetFromItemId,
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

test("buildTodayTimelineModel renders today's meetings, todayDay in tz, and tomorrow merge", () => {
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

  const model = buildTodayTimelineModel({ events, todos, nowMs, tz })
  assert.equal(model.todayDay, "2026-12-06")
  assert.equal(model.tomorrowDay, "2026-12-07")
  assert.equal(model.showNowLine, true)
  assert.equal(model.nowMinutes, 14 * 60 + 20)
  assert.equal(model.timedEvents.length, 2)
  assert.equal(model.timedEvents[0].status, "past")
  assert.equal(model.timedEvents[1].status, "current")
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

test("today timeline preserves side-by-side and short min-height meeting layout without done markers", () => {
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

  const events = [
    ev("ev_col_long", 10, 0, 11, 0),
    ev("ev_col_short", 10, 0, 10, 30),
    ev("ev_short_15", 13, 0, 13, 15),
  ]

  const m = buildTodayTimelineModel({ events, todos: [], nowMs, tz })
  assert.equal(m.todayDay, "2026-12-06")
  assert.equal(m.timedEvents.length, 3)

  const evColLong = m.timedEvents.find((x) => x.id === "ev_col_long")
  const evColShort = m.timedEvents.find((x) => x.id === "ev_col_short")
  const evShort15 = m.timedEvents.find((x) => x.id === "ev_short_15")
  assert.equal(evColLong?.cols, 2)
  assert.equal(evColShort?.cols, 2)
  assert.notEqual(evColLong?.col, evColShort?.col)
  assert.ok(evShort15 && evShort15.heightPx >= chatRightModel.TIMELINE_EVENT_MIN_HEIGHT_PX)
  assert.ok(evShort15 && evShort15.heightPx < chatRightModel.TIMELINE_EVENT_COMPACT_HEIGHT_PX)
})

test("extractItemOrigin uses serverOrigin fallback and extractRecentActions unwraps steve_tool_call without Steve placeholder", () => {
  const fromServer = extractItemOrigin({
    originMsgId: null,
    messages: [],
    serverOrigin: {
      kind: "schedule",
      label: "定期整理",
      text: "计划「对话整理」：52 段对话待整理",
      href: "#/auto?flow=flw_digest",
    },
  })
  assert.deepEqual(fromServer, {
    kind: "schedule",
    label: "定期整理",
    text: "计划「对话整理」：52 段对话待整理",
    href: "#/auto?flow=flw_digest",
  })

  const actions = extractRecentActions([
    [
      [
        "tool",
        "steve",
        "Steve",
        "Steve",
        "",
        "done",
        0,
        0,
        "",
        "steve_tool_call",
        "",
        "",
        false,
        "call_1",
        { name: "mcp_steve_steve_digest_read", arguments: { packet: "pkt_88", chunk: 1 } },
      ],
    ],
  ])
  assert.equal(actions.length, 1)
  assert.equal(actions[0].tool, "steve_digest_read")
  assert.notEqual(actions[0].verb, "Steve")
  assert.equal(actions[0].target, "pkt_88 #1")
})

test("targetFromItemId builds item/decision/doneToday keys and preserves tab only on same key", () => {
  const openItem = targetFromItemId("ST-10")
  assert.deepEqual(openItem, {
    key: "item:ST-10",
    entityKind: "item",
    entityId: "ST-10",
    itemId: "ST-10",
    sessionId: null,
    tab: "overview",
  })

  const withChangesTab = { ...openItem, tab: "changes" }
  assert.equal(targetFromItemId("ST-10", { previous: withChangesTab }).tab, "changes")
  assert.equal(targetFromItemId("ST-11", { previous: withChangesTab }).tab, "overview")

  const decideItem = targetFromItemId("ST-10", {
    decisionId: "dec_9",
    sessionId: "sess_9",
    previous: withChangesTab,
  })
  assert.deepEqual(decideItem, {
    key: "decision:dec_9",
    entityKind: "decision",
    entityId: "dec_9",
    itemId: "ST-10",
    sessionId: "sess_9",
    tab: "overview",
  })

  const doneItem = targetFromItemId("ST-12", { doneToday: true })
  assert.equal(doneItem.key, "done:item:ST-12")
  assert.equal(doneItem.entityKind, "item")
  assert.equal(doneItem.entityId, "ST-12")
  assert.equal(doneItem.itemId, "ST-12")
})
