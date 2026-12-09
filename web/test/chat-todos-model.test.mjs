import assert from "node:assert/strict"
import { test } from "node:test"
import {
  applyProjectFilterAndCap,
  buildChatTodoRows,
  countActiveItemWork,
  decisionTime,
  DEFAULT_COLLAPSED_GROUPS,
  FILTER_TTL_MS,
  GROUP_VISIBLE_LIMIT,
  isProjectFilterExpired,
  projectTag,
  readStoredProjectFilter,
  readStoredProjectFilterEntry,
  reconcileProjectFilter,
  runningTime,
  sourceKindForItem,
  sourceKindForTodo,
  writeStoredProjectFilter,
} from "../src/thread/chat-todos-model.ts"
import { DECIDE_VISIBLE_MAX, DONE_VISIBLE_MAX, STEVE_GOALS_VISIBLE_MAX } from "../src/thread/attention-placement.ts"

const NOW = new Date(2026, 11, 6, 9, 41, 0).getTime()
const MIN = 60_000

const decision = (extra = {}) => ({
  id: "dec_1",
  ws: "ws_1",
  kind: "approve",
  subject_type: "item",
  subject_id: "ST-1",
  item_id: null,
  session_id: null,
  question: { kind: "raw", text: "Approve rollout?" },
  draft: "",
  options: [],
  status: "open",
  result: null,
  requested_by: "steve",
  created: NOW - 5 * MIN,
  resolved: null,
  undo_until: null,
  space_id: null,
  tier: "decide",
  folded: null,
  revision: 1,
  ...extra,
})

const item = (extra = {}) => ({
  id: "ST-1",
  t: "Sample task",
  b: "steve",
  st: "run",
  phase: "active",
  source: "chat",
  src: ["chat", "chat"],
  project: null,
  progress: "",
  created: NOW - 30 * MIN,
  updated: NOW - 5 * MIN,
  ...extra,
})

const session = (extra = {}) => ({
  id: "sess_1",
  ws: "ws_1",
  no: 1,
  cwd: "",
  title: "Standalone session",
  status: "idle",
  created: NOW - 20 * MIN,
  updated: NOW - 2 * MIN,
  readonly: false,
  busy: false,
  queued: 0,
  ...extra,
})

const todo = (extra = {}) => ({
  id: "td_1",
  text: "Follow up",
  state: "open",
  item_id: null,
  matter: null,
  due: null,
  due_quote: null,
  due_kind: null,
  due_date: null,
  origin: { kind: "requested", by: "owner" },
  writer: "u1",
  created: NOW - 60 * MIN,
  updated: NOW - 60 * MIN,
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
  ...extra,
})

test("projectTag derives stable two-letter uppercase tags across naming styles", () => {
  assert.equal(projectTag("billing-api"), "BA")
  assert.equal(projectTag("ops_handbook"), "OH")
  assert.equal(projectTag("Data Platform"), "DP")
  assert.equal(projectTag("webSite"), "WS")
  assert.equal(projectTag("website"), "WE")
  assert.equal(projectTag("a"), "A")
  assert.equal(projectTag("结算中心"), "结")
  assert.equal(projectTag("  "), "PR")
})

test("time formatters never emit just-now and follow per-group rules", () => {
  assert.deepEqual(decisionTime(NOW - 5_000, NOW), { kind: "minutes", count: 1 })
  assert.deepEqual(decisionTime(NOW - 11 * MIN, NOW), { kind: "minutes", count: 11 })
  const earlierToday = new Date(2026, 11, 6, 8, 15, 0).getTime()
  assert.deepEqual(decisionTime(earlierToday, NOW), { kind: "hm", at: earlierToday })
  const yesterday = new Date(2026, 11, 5, 18, 0, 0).getTime()
  assert.deepEqual(decisionTime(yesterday, NOW), { kind: "date", at: yesterday })

  assert.deepEqual(runningTime(NOW - 5_000, NOW), { kind: "span", ms: MIN })
  assert.deepEqual(runningTime(NOW - 21 * MIN, NOW), { kind: "span", ms: 21 * MIN })
})

test("sourceKindForTodo maps calendar, mail, chat, note, and personal sources cleanly", () => {
  assert.equal(sourceKindForTodo(todo({ block_event: "evt_1" })).kind, "calendar")
  assert.equal(sourceKindForTodo(todo({ sources: [{ conv: "calendar:c1", message: "1", name: "日历", href: null, excerpt: null }] })).kind, "calendar")
  assert.equal(sourceKindForTodo(todo({ sources: [{ conv: "mail_thread:m1", message: "1", name: "邮件", href: "#/mail/t/m1", excerpt: null }] })).kind, "mail")
  assert.equal(sourceKindForTodo(todo({ sources: [{ conv: "space:sp1", message: "1", name: "SRE 群", href: "#/channels/space/sp1", excerpt: null }] })).kind, "chat")
  assert.equal(sourceKindForTodo(todo({ matter: { id: "mt_1", title: "周会纪要" } })).kind, "doc")
  assert.equal(sourceKindForTodo(todo()).kind, "personal")
})

test("buildChatTodoRows classifies all 4 groups, inherits todo project from linked item, and avoids duplicates", () => {
  const projects = [
    { id: "p_web", name: "website", path: "/srv/website", archived: false },
    { id: "p_bill", name: "billing-api", path: "/srv/billing-api", archived: false },
    { id: "p_arch", name: "legacy-sync", path: "/srv/legacy", archived: true },
  ]
  const bots = {
    steve: { id: "steve", main: true, harness: "codex" },
    codex_bot: { id: "codex_bot", main: false, harness: "codex" },
    claude_bot: { id: "claude_bot", main: false, harness: "claude" },
  }
  const built = buildChatTodoRows({
    now: NOW,
    projects,
    bots,
    decisions: [
      decision({ id: "d_bill", item_id: "ST-1", subject_id: "ST-1", created: NOW - 1 * MIN }),
      decision({
        id: "d_chat",
        subject_type: "chan_message",
        subject_id: "cm_1",
        space_id: "sp_sre",
        draft: "已拟好回复",
        question: { kind: "raw", text: "下周三变更窗口" },
        created: NOW - 11 * MIN,
      }),
      decision({ id: "d_folded", tier: "folded", folded: "low_priority" }),
      decision({ id: "d_mem", kind: "confirm", subject_type: "mem", tier: "decide" }),
      decision({ id: "d_snoozed_dec", item_id: "ST-2", tier: "decide" }),
    ],
    items: [
      item({ id: "ST-1", t: "退款接口限流方案", b: "codex_bot", st: "wait", waits: [{ q: "选方案" }], project: "p_bill" }),
      item({ id: "ST-2", t: "已推迟事项", st: "wait", snoozeUntil: NOW + 60 * MIN, waits: [{ q: "等会儿" }] }),
      item({ id: "ST-3", t: "修复对账任务超时", b: "claude_bot", st: "run", project: "p_bill", progress: "测试", planDone: 3, planTotal: 5, updated: NOW - 5 * MIN }),
      item({ id: "ST-4", t: "待合并交付", b: "codex_bot", st: "run", phase: "closing", project: "p_web", created: NOW - 2 * MIN, updated: NOW - 2 * MIN }),
      item({ id: "ST-5", t: "昨日已完成", st: "done", updated: new Date(2026, 11, 5, 17, 0).getTime() }),
      item({ id: "ST-6", t: "今日已完成事项", st: "done", project: "p_bill", updated: new Date(2026, 11, 6, 9, 10).getTime() }),
      item({ id: "ST-FAIL", t: "失败卡住事项", st: "fail", project: "p_bill", progress: "编译超时", updated: NOW - 2 * MIN }),
    ],
    sessions: [
      session({ id: "s_bound", item_id: "ST-3", status: "running", harness: "claude", created: NOW - 5 * MIN, updated: NOW - 5 * MIN }),
      session({ id: "s_standalone", status: "running", cwd: "/srv/website/", title: "检查官网缓存", harness: "codex", created: NOW - 18 * MIN, updated: NOW - 18 * MIN }),
      session({ id: "s_idle", status: "idle", busy: false, cwd: "/srv/website" }),
    ],
    todos: [
      todo({ id: "td_due", text: "看交接文档", due: new Date(2026, 11, 6, 15, 0).getTime(), sources: [{ conv: "calendar:c1", message: "1", name: "日程", href: null, excerpt: null }] }),
      todo({
        id: "td_proj",
        text: "补齐限流文档",
        item_id: "ST-3",
        due_date: "2026-12-08",
        origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } },
        sources: [{ conv: "mail_thread:m1", message: "2", name: "邮件", href: "#/mail/t/m1", excerpt: null, account: { id: "conn_w", label: "Work", adapter: "mail" } }],
      }),
      todo({ id: "td_snoozed", text: "已推迟待办", snooze_until: NOW + 60 * MIN }),
      todo({ id: "td_handed", text: "已转交事项", state: "handed", item_id: "ST-3" }),
      todo({ id: "td_goal", text: "季度目标", kind: "goal", progress: { done: 2, open: 3, dropped: 0, total: 5, pct: 40 } }),
      todo({ id: "td_done_today", text: "发周报", state: "done", closed: new Date(2026, 11, 6, 9, 5).getTime() }),
    ],
  })

  // Decisions exclude folded, mem, and snoozed item; failed/stuck items without open decision surface in decide
  assert.deepEqual(built.decide.map((r) => r.entityId), ["d_bill", "d_chat", "ST-FAIL"])
  assert.equal(built.decide[0].projectId, "p_bill")
  assert.equal(built.decide[0].projectTag, "BA")
  assert.equal(built.decide[1].projectId, null)
  assert.equal(built.decide[1].note, "Draft ready")
  assert.equal(built.decide[2].entityKind, "item")

  // Left.Mine excludes due-today td_due (placed in Right.Upcoming), includes later/no-date todos & open goals
  assert.deepEqual(built.todo.map((r) => r.entityId), ["td_proj", "td_goal"])
  assert.equal(built.todo[0].projectId, "p_bill")
  assert.equal(built.todo[0].isInferred, true)
  assert.equal(built.todo[0].sourceHref, "#/mail/t/m1")
  assert.deepEqual(built.todo[0].sourceAccount, { id: "conn_w", label: "Work", adapter: "mail" })
  assert.equal(built.todo[0].dueUrgent, false)
  assert.deepEqual(built.todo[1].goalProgress, { done: 2, total: 5 })

  // Running includes ST-4 (closing), ST-3 (not duplicated with d_bill/s_bound), and standalone running session matched by normalized cwd
  assert.deepEqual(built.running.map((r) => r.entityId), ["ST-4", "ST-3", "s_standalone"])
  assert.equal(built.running[2].projectId, "p_web")
  assert.equal(built.idle.length, 0)

  // Done today distinguishes item vs you and excludes yesterday's closures
  assert.deepEqual(built.doneToday.map((r) => [r.entityId, r.doneBy]), [
    ["ST-6", "item"],
    ["td_done_today", "you"],
  ])

  // Projects list preserves fixed alphabetical order and omits archived project with 0 open rows
  assert.deepEqual(built.projects.map((p) => [p.name, p.openCount]), [
    ["billing-api", 4],
    ["website", 2],
  ])
  assert.equal(built.unattachedOpenCount, 2)
  assert.equal(built.totalOpenCount, 8)
})

test("applyProjectFilterAndCap folds urgent rows, applies per-group caps (decide=3, todo=5, done=3), and defaults", () => {
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("running"), true)
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("idle"), true)
  assert.equal(DEFAULT_COLLAPSED_GROUPS.has("done"), true)

  const projects = [
    { id: "p_a", name: "alpha-svc", path: "/a", archived: false },
    { id: "p_b", name: "beta-app", path: "/b", archived: false },
  ]
  const todos = Array.from({ length: 7 }, (_, i) =>
    todo({
      id: `td_a_${i}`,
      text: `Alpha todo ${i}`,
      item_id: "ST-A",
      due_date: "2026-12-10",
    }),
  )
  todos.push(
    todo({ id: "td_un_due_today", text: "今天到期私聊", due_date: "2026-12-06" }),
    todo({ id: "td_un_later_1", text: "下周待办 1", due_date: "2026-12-10" }),
    todo({ id: "td_un_later_2", text: "下周待办 2", due_date: "2026-12-11" }),
    ...Array.from({ length: 5 }, (_, i) =>
      todo({ id: `td_done_${i}`, text: `Done ${i}`, state: "done", closed: NOW - (i + 1) * MIN }),
    ),
  )
  const built = buildChatTodoRows({
    now: NOW,
    projects,
    bots: {},
    decisions: [
      decision({ id: "d_a", item_id: "ST-A", created: NOW - 1 * MIN }),
      decision({ id: "d_a2", item_id: "ST-A", created: NOW - 2 * MIN }),
      decision({ id: "d_a3", item_id: "ST-A", created: NOW - 3 * MIN }),
      decision({ id: "d_a4", item_id: "ST-A", created: NOW - 4 * MIN }),
      decision({ id: "d_b", item_id: "ST-B", created: NOW - 5 * MIN }),
    ],
    items: [
      item({ id: "ST-A", t: "Alpha review", st: "wait", project: "p_a" }),
      item({ id: "ST-A2", t: "Alpha task", st: "run", project: "p_a" }),
      item({ id: "ST-B", t: "Beta review", st: "wait", project: "p_b" }),
      item({ id: "ST-B2", t: "Beta task", st: "run", project: "p_b", dispatching: true }),
      item({ id: "ST-UN", t: "Unattached task", st: "run", project: null, waitingSubtasks: true }),
    ],
    sessions: [
      session({ id: "s_a2", item_id: "ST-A2", status: "running", created: NOW - 10 * MIN, updated: NOW - 10 * MIN }),
    ],
    todos,
  })

  // Unfiltered caps: decide -> DECIDE_VISIBLE_MAX = 3; todo (excluding today-due td_un_due_today!) -> GROUP_VISIBLE_LIMIT = 5; doneToday -> DONE_VISIBLE_MAX = 3
  const unfiltered = applyProjectFilterAndCap(built, { kind: "all" }, new Set())
  const decideGroupAll = unfiltered.groups.find((g) => g.id === "decide")
  const todoGroupAll = unfiltered.groups.find((g) => g.id === "todo")
  assert.equal(decideGroupAll.visibleRows.length, DECIDE_VISIBLE_MAX)
  assert.equal(decideGroupAll.overflowCount, 2)
  assert.equal(todoGroupAll.visibleRows.length, GROUP_VISIBLE_LIMIT)
  assert.equal(todoGroupAll.overflowCount, 4)
  assert.equal(unfiltered.doneTodayCount, 5)
  assert.equal(unfiltered.visibleDoneToday.length, DONE_VISIBLE_MAX)
  assert.equal(unfiltered.doneOverflowCount, 2)

  // Expanded groups lift caps
  const expanded = applyProjectFilterAndCap(built, { kind: "all" }, new Set(["decide", "todo", "done"]))
  assert.equal(expanded.groups.find((g) => g.id === "decide").visibleRows.length, 5)
  assert.equal(expanded.groups.find((g) => g.id === "todo").visibleRows.length, 9)
  assert.equal(expanded.visibleDoneToday.length, 5)
  assert.equal(expanded.doneOverflowCount, 0)

  // Filter to alpha-svc: Beta decision folds into decide urgent; ST-B2 + td_un_later_* + ST-UN go into hiddenOtherProjects (1) / hiddenUnattached (3)
  const filteredA = applyProjectFilterAndCap(built, { kind: "project", projectId: "p_a" }, new Set())
  const gDecide = filteredA.groups.find((g) => g.id === "decide")
  const gTodo = filteredA.groups.find((g) => g.id === "todo")
  const gRun = filteredA.groups.find((g) => g.id === "running")
  assert.equal(gDecide.totalMatching, 4)
  assert.deepEqual(gDecide.visibleRows.map((r) => r.entityId), ["d_a", "d_a2", "d_a3"])
  assert.deepEqual(gDecide.foldedUrgent.map((r) => r.entityId), ["d_b"])
  assert.equal(gDecide.totalMatching + gDecide.foldedUrgent.length, filteredA.totalDecideCount)

  assert.equal(gTodo.totalMatching, 7)
  assert.equal(gTodo.visibleRows.length, GROUP_VISIBLE_LIMIT)
  assert.equal(gTodo.overflowCount, 2)
  assert.equal(gTodo.foldedUrgent.length, 0)

  assert.deepEqual(gRun.visibleRows.map((r) => r.entityId), ["ST-A2"])
  assert.equal(filteredA.hiddenOtherProjects, 1)
  assert.equal(filteredA.hiddenUnattached, 3)

  // Filter to "none" (不属于项目): td_un_due_today stays in Right.Upcoming, only later unattached todos match
  const filteredNone = applyProjectFilterAndCap(built, { kind: "none" }, new Set())
  assert.equal(filteredNone.groups.find((g) => g.id === "decide").totalMatching, 0)
  assert.equal(filteredNone.groups.find((g) => g.id === "decide").foldedUrgent.length, 5)
  assert.deepEqual(filteredNone.groups.find((g) => g.id === "todo").visibleRows.map((r) => r.entityId), ["td_un_later_1", "td_un_later_2"])
  assert.deepEqual(filteredNone.groups.find((g) => g.id === "running").visibleRows.map((r) => r.entityId), ["ST-UN"])
})

test("sessionStorage project filter persistence respects workspace isolation, TTL expiry, and reconciliation", () => {
  const map = new Map()
  const storage = {
    getItem: (k) => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, v),
    removeItem: (k) => map.delete(k),
  }

  writeStoredProjectFilter(storage, "ws_1", { kind: "project", projectId: "p_bill" }, NOW)
  writeStoredProjectFilter(storage, "ws_2", { kind: "none" }, NOW)
  assert.deepEqual(readStoredProjectFilter(storage, "ws_1", NOW + 1000), { kind: "project", projectId: "p_bill" })
  assert.deepEqual(readStoredProjectFilter(storage, "ws_2", NOW + 1000), { kind: "none" })

  // Expires cleanly after TTL
  assert.deepEqual(readStoredProjectFilter(storage, "ws_1", NOW + FILTER_TTL_MS + 1), { kind: "all" })

  // Corrupt entry falls back safely
  storage.setItem("steve-chat-todo-filter:ws_3", "{not-json")
  assert.deepEqual(readStoredProjectFilter(storage, "ws_3", NOW), { kind: "all" })

  // Reconciles missing project back to "all"
  assert.deepEqual(reconcileProjectFilter({ kind: "project", projectId: "gone" }, new Set(["p_bill"])), { kind: "all" })
  assert.deepEqual(reconcileProjectFilter({ kind: "none" }, new Set(["p_bill"])), { kind: "none" })
})

test("buildChatTodoRows separates idle items into idle group and matches countActiveItemWork", () => {
  const projects = [
    { id: "p_bill", name: "billing-api", path: "/srv/billing-api", archived: false },
    { id: "p_web", name: "website", path: "/srv/website", archived: false },
  ]
  const items = [
    item({ id: "ST-IDLE", t: "无人推进事项", st: "run", project: "p_bill", created: NOW - 90 * MIN, updated: NOW - 45 * MIN }),
    item({ id: "ST-WORK", t: "正在跑会话", st: "run", project: "p_bill", updated: NOW - 4 * MIN }),
    item({ id: "ST-DISP", t: "正在分配执行者", st: "run", project: "p_bill", dispatching: true, created: NOW - 5 * MIN, updated: NOW - 5 * MIN }),
    item({ id: "ST-QUEUE", t: "消息排队中", st: "run", project: "p_bill", hasQueued: true, created: NOW - 6 * MIN, updated: NOW - 6 * MIN }),
    item({ id: "ST-SUB", t: "等待子任务", st: "run", project: "p_bill", waitingSubtasks: true, created: NOW - 7 * MIN, updated: NOW - 7 * MIN }),
    item({ id: "ST-CLOSE", t: "收尾合入中", st: "run", phase: "closing", project: "p_bill", created: NOW - 8 * MIN, updated: NOW - 8 * MIN }),
    item({ id: "ST-SNOOZE", t: "暂缓事项", st: "run", project: "p_web", snoozeUntil: NOW + 60 * MIN, created: NOW - 1 * MIN, updated: NOW - 1 * MIN }),
  ]
  const sessions = [
    session({ id: "s_work", item_id: "ST-WORK", status: "running", created: NOW - 28 * MIN, updated: NOW - 5_000 }),
    session({ id: "s_ended", item_id: "ST-IDLE", status: "idle", busy: false, created: NOW - 10 * MIN, updated: NOW - 10 * MIN }),
  ]
  const built = buildChatTodoRows({
    now: NOW,
    projects,
    bots: {},
    decisions: [],
    items,
    sessions,
    todos: [],
    labels: {
      itemStateText: (kind) => `state:${kind}`,
      idleNote: "没人在做",
    },
  })

  assert.deepEqual(
    built.running.map((r) => r.entityId),
    ["ST-DISP", "ST-QUEUE", "ST-SUB", "ST-CLOSE", "ST-WORK"],
  )
  // MF-1: running item uses session created timestamp (28m), not recent heartbeat updated (5s -> 1m)
  assert.deepEqual(built.running[4].time, { kind: "span", ms: 28 * MIN })
  assert.deepEqual(built.idle.map((r) => r.entityId), ["ST-IDLE"])
  assert.equal(built.idle[0].note, "没人在做")
  assert.deepEqual(built.idle[0].time, { kind: "minutes", count: 45 })
  assert.equal(built.totalOpenCount, 6)
  assert.equal(built.projects.find((p) => p.id === "p_bill").openCount, 6)

  // Filter to website excludes billing-api's idle item into hiddenOtherProjects
  const filteredWeb = applyProjectFilterAndCap(built, { kind: "project", projectId: "p_web" }, new Set())
  assert.equal(filteredWeb.groups.find((g) => g.id === "idle").totalMatching, 0)
  assert.equal(filteredWeb.hiddenOtherProjects, 6)

  // MF-2 + S7: sidebar items count === running + idle, snoozed excluded
  const counts = countActiveItemWork({ items, sessions, decisions: [], now: NOW })
  assert.equal(counts.running, built.running.length + built.idle.length)
})

test("MF-3 & S1 & S6: standalone decide session dedup, cwd project attribution, 59m floor, and running item with empty waits", () => {
  const projects = [
    { id: "p_bill", name: "billing-api", path: "/srv/billing-api", archived: false },
    { id: "p_web", name: "website", path: "/srv/website", archived: false },
  ]
  // S1: 59m45s stays 59m (never 60m); 60m00s becomes clock time
  assert.deepEqual(decisionTime(NOW - (59 * MIN + 45_000), NOW), { kind: "minutes", count: 59 })
  assert.deepEqual(decisionTime(NOW - 60 * MIN, NOW), { kind: "hm", at: NOW - 60 * MIN })

  const items = [
    // S6: running item with empty waits[] + active session, plus an open decide decision pointing to it
    item({ id: "ST-DEC", t: "运行中待决定", st: "run", waits: [], project: "p_bill" }),
  ]
  const sessions = [
    session({ id: "s_dec_item", item_id: "ST-DEC", status: "running", created: NOW - 10 * MIN, updated: NOW - 2 * MIN }),
    session({ id: "s_stand_wait", item_id: null, status: "running", cwd: "/srv/website/", title: "独立审批会话", created: NOW - 12 * MIN, updated: NOW - 1 * MIN }),
  ]
  const decisions = [
    decision({ id: "d_item_empty_waits", item_id: "ST-DEC", subject_type: "release", subject_id: "rel_1", tier: "decide", created: NOW - 2 * MIN }),
    decision({ id: "d_stand_tool", item_id: null, session_id: "s_stand_wait", subject_type: "tool_call", subject_id: "tc_1", tier: "decide", created: NOW - 3 * MIN }),
  ]
  const built = buildChatTodoRows({
    now: NOW,
    projects,
    bots: {},
    decisions,
    items,
    sessions,
    todos: [],
  })

  // Both appear exclusively in decide, zero duplicates in running; standalone decision gets project from session cwd
  assert.deepEqual(built.decide.map((r) => r.entityId), ["d_item_empty_waits", "d_stand_tool"])
  assert.equal(built.decide[1].projectId, "p_web")
  assert.equal(built.running.length, 0)
  assert.equal(built.idle.length, 0)

  const counts = countActiveItemWork({ items, sessions, decisions, now: NOW })
  assert.deepEqual(counts, { running: 0, waiting: 1 })
})

test("buildChatTodoRows prefers live running/starting session over newer idle session (W-S5)", () => {
  const projects = [{ id: "p_bill", name: "billing-api", path: "/srv/billing-api" }]
  const items = [
    item({ id: "ST-LIVE", t: "运行中任务", st: "run", project: "p_bill", created: NOW - 40 * MIN, updated: NOW - 2 * MIN }),
    item({ id: "ST-START", t: "启动中任务", st: "run", project: "p_bill", created: NOW - 35 * MIN, updated: NOW - 1 * MIN }),
  ]
  const sessions = [
    session({ id: "s_live_old", item_id: "ST-LIVE", no: 1, status: "running", created: NOW - 28 * MIN, updated: NOW - 2 * MIN }),
    session({ id: "s_idle_new", item_id: "ST-LIVE", no: 2, status: "idle", created: NOW - 2 * MIN, updated: NOW - 2 * MIN }),
    session({ id: "s_start_old", item_id: "ST-START", no: 1, status: "starting", created: NOW - 15 * MIN, updated: NOW - 1 * MIN }),
    session({ id: "s_idle_newer", item_id: "ST-START", no: 3, status: "idle", created: NOW - 1 * MIN, updated: NOW - 1 * MIN }),
  ]
  const built = buildChatTodoRows({
    now: NOW,
    projects,
    bots: {},
    decisions: [],
    items,
    sessions,
    todos: [],
  })

  const liveRow = built.running.find((r) => r.entityId === "ST-LIVE")
  const startRow = built.running.find((r) => r.entityId === "ST-START")
  assert.deepEqual(liveRow?.time, { kind: "span", ms: 28 * MIN })
  assert.deepEqual(startRow?.time, { kind: "span", ms: 15 * MIN })
})

test("stored project filter entry & expiry tolerate missing or quota-failing sessionStorage (W-MF-2)", () => {
  assert.deepEqual(readStoredProjectFilterEntry(null, "ws_1", NOW), { filter: { kind: "all" }, savedAt: null })
  assert.equal(isProjectFilterExpired(null, NOW), false)
  assert.equal(isProjectFilterExpired(null, NOW + FILTER_TTL_MS * 10), false)
  assert.equal(isProjectFilterExpired(NOW, NOW + 60_000), false)
  assert.equal(isProjectFilterExpired(NOW, NOW + FILTER_TTL_MS), false)
  assert.equal(isProjectFilterExpired(NOW, NOW + FILTER_TTL_MS + 1), true)

  const throwingStorage = {
    getItem() { throw new Error("SecurityError") },
    setItem() { throw new Error("QuotaExceededError") },
    removeItem() { throw new Error("SecurityError") },
  }
  assert.doesNotThrow(() => writeStoredProjectFilter(throwingStorage, "ws_1", { kind: "project", projectId: "p_bill" }, NOW))
  assert.deepEqual(readStoredProjectFilterEntry(throwingStorage, "ws_1", NOW), { filter: { kind: "all" }, savedAt: null })

  const mem = new Map()
  const okStorage = {
    getItem: (k) => mem.get(k) ?? null,
    setItem: (k, v) => mem.set(k, v),
    removeItem: (k) => mem.delete(k),
  }
  writeStoredProjectFilter(okStorage, "ws_1", { kind: "project", projectId: "p_bill" }, NOW)
  assert.deepEqual(readStoredProjectFilterEntry(okStorage, "ws_1", NOW + 60_000), {
    filter: { kind: "project", projectId: "p_bill" },
    savedAt: NOW,
  })
  assert.deepEqual(readStoredProjectFilterEntry(okStorage, "ws_1", NOW + FILTER_TTL_MS + 1), {
    filter: { kind: "all" },
    savedAt: null,
  })
})

test("buildChatTodoRows excludes folded bot notices and expired channel fail decisions from decide", () => {
  const built = buildChatTodoRows({
    now: NOW,
    projects: [],
    bots: {},
    decisions: [
      decision({
        id: "dec_bot_auto",
        kind: "propose",
        subject_type: "item_proposal",
        subject_id: "prop_auto",
        item_id: null,
        tier: "folded",
        folded: "low_priority",
        question: {
          kind: "key",
          template: {
            code: "item_proposal",
            path: "bot_notice",
            source_ref: {
              kind: "channel_space",
              connection_id: "con_1",
              adapter: "feishu_user",
              space_id: "sp_1",
            },
            source_label: "Ops Alerts",
            sender_name: "AlertBot",
            space_id: "sp_1",
            title: "[warning] Function latency ...",
            summary: "[warning] Function latency ...",
            total_count: 2,
            first_at: NOW - 10 * MIN,
            last_at: NOW - 5 * MIN,
            tier_decide: false,
            recent: [],
          },
        },
      }),
      decision({
        id: "dec_fail_expired",
        kind: "fail",
        subject_type: "chan_message",
        subject_id: "cm_1",
        status: "expired",
        tier: "folded",
        folded: "expired",
        draft: "已发送的回复",
        question: { kind: "raw", text: "发往群里的消息失败" },
      }),
      decision({
        id: "dec_bot_item",
        kind: "propose",
        subject_type: "item_proposal",
        subject_id: "prop_item",
        item_id: null,
        tier: "decide",
        folded: null,
        question: {
          kind: "key",
          template: {
            code: "item_proposal",
            path: "chat_proposal",
            source_ref: {
              kind: "channel_space",
              connection_id: "con_2",
              adapter: "feishu_user",
              space_id: "sp_2",
            },
            source_label: "核心告警",
            sender_name: "OncallBot",
            space_id: "sp_2",
            title: "处理核心告警",
            summary: "处理核心告警",
            total_count: 1,
            first_at: NOW - 3 * MIN,
            last_at: NOW - 3 * MIN,
            tier_decide: true,
            recent: [],
          },
        },
      }),
    ],
    items: [],
    sessions: [],
    todos: [],
  })

  assert.deepEqual(built.decide.map((r) => r.entityId), ["dec_bot_item"])
})

test("buildChatTodoRows aligns todayDay across timezones for done items", () => {
  const tzLA = "America/Los_Angeles"
  const tzSH = "Asia/Shanghai"
  // 2026-12-06T20:00:00Z = 2026-12-07 04:00 in Asia/Shanghai, 2026-12-06 12:00 in America/Los_Angeles.
  const crossDayNow = Date.UTC(2026, 11, 6, 20, 0, 0)
  // 2026-12-06T15:00:00Z = 2026-12-06 23:00 in Asia/Shanghai, 2026-12-06 07:00 in America/Los_Angeles.
  const dec6Utc15 = Date.UTC(2026, 11, 6, 15, 0, 0)

  const items = [
    item({ id: "ST-DONE-1", t: "普通已办", st: "done", updated: NOW - 20 * MIN }),
    item({ id: "ST-MEETING-NOTE", t: "评审会议纪要", st: "done", updated: NOW - 15 * MIN }),
  ]
  const built = buildChatTodoRows({
    now: NOW,
    tz: tzSH,
    projects: [],
    bots: {},
    decisions: [],
    items,
    sessions: [],
    todos: [],
  })
  const snap = applyProjectFilterAndCap(built, { kind: "all" }, new Set())
  assert.deepEqual(
    built.doneToday.map((r) => r.entityId),
    ["ST-MEETING-NOTE", "ST-DONE-1"],
  )
  assert.equal(snap.doneToday.length, 2)
  assert.equal(snap.doneTodayCount, 2)

  // Timezone parity check across UTC midnight:
  const crossItems = [item({ id: "ST-TZ", t: "跨时区已办", st: "done", updated: dec6Utc15 })]
  const builtLA = buildChatTodoRows({
    now: crossDayNow,
    tz: tzLA,
    projects: [],
    bots: {},
    decisions: [],
    items: crossItems,
    sessions: [],
    todos: [],
  })
  const builtSH = buildChatTodoRows({
    now: crossDayNow,
    tz: tzSH,
    projects: [],
    bots: {},
    decisions: [],
    items: crossItems,
    sessions: [],
    todos: [],
  })
  assert.deepEqual(builtLA.doneToday.map((r) => r.entityId), ["ST-TZ"])
  assert.deepEqual(builtSH.doneToday.map((r) => r.entityId), [])
})

test("todos model dueDay, isOverdue, and dueWhen respect explicit IANA tz", async () => {
  const { dueDay, isOverdue, dueWhen } = await import("../src/todos/model.ts")
  const moment = Date.UTC(2026, 11, 6, 20, 0) // 20:00 UTC on Dec 6 = 04:00 CST on Dec 7
  const timedTodo = { due: Date.UTC(2026, 11, 6, 23, 30), due_date: null }
  assert.equal(dueDay(timedTodo, "UTC"), "2026-12-06")
  assert.equal(dueDay(timedTodo, "Asia/Shanghai"), "2026-12-07")

  const dateOnlyTodo = { due: null, due_date: "2026-12-06" }
  assert.equal(isOverdue(dateOnlyTodo, moment, "UTC"), false)
  assert.equal(isOverdue(dateOnlyTodo, moment, "Asia/Shanghai"), true)

  const whenUtc = dueWhen(timedTodo, moment, "UTC")
  const whenSh = dueWhen(timedTodo, moment, "Asia/Shanghai")
  assert.deepEqual(whenUtc, { rel: "today", day: "2026-12-06", time: "23:30", overdue: false })
  assert.deepEqual(whenSh, { rel: "today", day: "2026-12-07", time: "07:30", overdue: false })
})

test("buildChatTodoRows shows sendFailed instead of draftReady for fail-kind message decisions", () => {
  const built = buildChatTodoRows({
    now: NOW,
    projects: [],
    bots: { steve: { id: "steve", main: true, harness: "claude" } },
    decisions: [
      decision({
        id: "d_fail_chat",
        kind: "fail",
        subject_type: "chan_message",
        subject_id: "cm_fail_1",
        space_id: "sp_readonly",
        draft: "这是一条因为只读群没发出去的消息原文。",
        question: { kind: "raw", text: "渠道服务不允许在这个会话里发送（-32006）" },
        created: NOW - 3 * MIN,
      }),
      decision({
        id: "d_fail_mail",
        kind: "fail",
        subject_type: "mail_draft",
        subject_id: "md_fail_1",
        draft: "一封发送失败的邮件正文。",
        question: { kind: "raw", text: "发送邮件失败" },
        created: NOW - 4 * MIN,
      }),
      decision({
        id: "d_approve_chat",
        kind: "approve",
        subject_type: "chan_message",
        subject_id: "cm_draft_1",
        space_id: "sp_ops",
        draft: "已为你拟好的回复草稿。",
        question: { kind: "raw", text: "确认发送到运维群" },
        created: NOW - 5 * MIN,
      }),
      decision({
        id: "d_ask_chat",
        kind: "ask",
        subject_type: "chan_message",
        subject_id: "cm_ask_1",
        space_id: "sp_ops",
        draft: "候选回复建议。",
        question: { kind: "raw", text: "李雷问今天什么时候发布" },
        created: NOW - 6 * MIN,
      }),
    ],
    items: [],
    sessions: [],
    todos: [],
    labels: {
      draftReady: "回复已拟好",
      sendFailed: "没有发出去",
    },
  })

  const byId = new Map(built.decide.map((r) => [r.entityId, r]))
  assert.equal(byId.get("d_fail_chat")?.note, "没有发出去")
  assert.notEqual(byId.get("d_fail_chat")?.note, "回复已拟好")
  assert.equal(byId.get("d_fail_mail")?.note, "没有发出去")
  assert.equal(byId.get("d_approve_chat")?.note, "回复已拟好")
  assert.equal(byId.get("d_ask_chat")?.note, "")
  assert.notEqual(byId.get("d_ask_chat")?.note, "回复已拟好")

  // Default English fallback when sendFailed label is omitted.
  const builtDefault = buildChatTodoRows({
    now: NOW,
    projects: [],
    bots: {},
    decisions: [
      decision({
        id: "d_fail_default",
        kind: "fail",
        subject_type: "chan_message",
        subject_id: "cm_fail_2",
        draft: "Proposed outbound body.",
        question: { kind: "raw", text: "Channel rejected" },
        created: NOW - 2 * MIN,
      }),
    ],
    items: [],
    sessions: [],
    todos: [],
  })
  assert.equal(builtDefault.decide[0]?.note, "Not sent")
})

test("buildChatTodoRows shows sendUnknown instead of sendFailed for uncertain fail-kind message decisions", () => {
  const built = buildChatTodoRows({
    now: NOW,
    projects: [],
    bots: { steve: { id: "steve", main: true, harness: "claude" } },
    decisions: [
      decision({
        id: "d_unknown_chat",
        kind: "fail",
        subject_type: "chan_message",
        subject_id: "cm_unk_1",
        space_id: "sp_ops",
        draft: "发送结果不明的消息正文。",
        options: ["sent", "retry", "discard"],
        question: { kind: "raw", text: "发送超时，结果未知" },
        created: NOW - 3 * MIN,
      }),
      decision({
        id: "d_unknown_mail",
        kind: "fail",
        subject_type: "mail_draft",
        subject_id: "md_unk_1",
        draft: "发送结果不明的邮件正文。",
        options: ["confirmed_not_sent", "discard"],
        question: { kind: "raw", text: "邮件发送结果不明" },
        created: NOW - 4 * MIN,
      }),
      decision({
        id: "d_confirmed_fail_chat",
        kind: "fail",
        subject_type: "chan_message",
        subject_id: "cm_fail_confirmed",
        space_id: "sp_ops",
        draft: "明确没发出去的消息正文。",
        options: ["retry", "discard"],
        question: { kind: "raw", text: "渠道发送失败" },
        created: NOW - 5 * MIN,
      }),
      decision({
        id: "d_confirmed_fail_mail",
        kind: "fail",
        subject_type: "mail_draft",
        subject_id: "md_fail_confirmed",
        draft: "明确没发出去的邮件正文。",
        options: ["retry", "discard"],
        question: { kind: "raw", text: "邮件发送失败" },
        created: NOW - 6 * MIN,
      }),
    ],
    items: [],
    sessions: [],
    todos: [],
    labels: {
      draftReady: "回复已拟好",
      sendFailed: "没有发出去",
      sendUnknown: "可能已经发出，正在核对",
    },
  })

  const byId = new Map(built.decide.map((r) => [r.entityId, r]))
  assert.equal(byId.get("d_unknown_chat")?.note, "可能已经发出，正在核对")
  assert.notEqual(byId.get("d_unknown_chat")?.note, "没有发出去")
  assert.notEqual(byId.get("d_unknown_chat")?.note, "回复已拟好")
  assert.equal(byId.get("d_unknown_mail")?.note, "可能已经发出，正在核对")
  assert.notEqual(byId.get("d_unknown_mail")?.note, "没有发出去")
  assert.notEqual(byId.get("d_unknown_mail")?.note, "回复已拟好")
  assert.equal(byId.get("d_confirmed_fail_chat")?.note, "没有发出去")
  assert.equal(byId.get("d_confirmed_fail_mail")?.note, "没有发出去")

  const builtDefault = buildChatTodoRows({
    now: NOW,
    projects: [],
    bots: {},
    decisions: [
      decision({
        id: "d_unknown_default",
        kind: "fail",
        subject_type: "chan_message",
        subject_id: "cm_unk_2",
        draft: "Uncertain outbound body.",
        options: ["sent", "retry", "discard"],
        question: { kind: "raw", text: "Uncertain timeout" },
        created: NOW - 2 * MIN,
      }),
    ],
    items: [],
    sessions: [],
    todos: [],
  })
  assert.equal(builtDefault.decide[0]?.note, "May have been sent, checking")
  assert.notEqual(builtDefault.decide[0]?.note, "Not sent")
})

test("sourceKindForItem maps all Hub ItemSourceKind codes exhaustively and rejects unknown values", () => {
  const expected = {
    chat: "chat",
    chat_proposal: "chat",
    chan: "chat",
    mail: "mail",
    sched: "calendar",
    digest_parent: "calendar",
    digest_batch: "calendar",
    manual: "personal",
    fork: "session",
    script: "session",
    workflow: "session",
    sig: "signal",
    mcp: "integration",
    a2a: "integration",
  }
  for (const [hubCode, bucket] of Object.entries(expected)) {
    assert.equal(sourceKindForItem(hubCode), bucket, `${hubCode} -> ${bucket}`)
  }
  assert.throws(() => sourceKindForItem("bogus"), /Unknown item source kind: bogus/)

  const built = buildChatTodoRows({
    now: NOW,
    tz: "Asia/Shanghai",
    projects: [],
    bots: {},
    decisions: [],
    items: [
      // Localized label in src[0] says "对话", while canonical Hub code is "sig" -> must map to "signal".
      item({ id: "ST-SIG", t: "Signal item", st: "done", source: "sig", src: ["对话", "sig"], updated: NOW - 5 * MIN }),
      item({ id: "ST-MCP", t: "MCP item", st: "run", source: "mcp", src: ["MCP · external", "mcp"], dispatching: true, updated: NOW - 2 * MIN }),
      item({ id: "ST-PROP", t: "Chat proposal", st: "run", source: "chat_proposal", src: ["对话里别人的提议", "chat_proposal"], dispatching: true, updated: NOW - 1 * MIN }),
    ],
    sessions: [],
    todos: [],
  })
  assert.equal(built.doneToday.find((r) => r.entityId === "ST-SIG")?.sourceKind, "signal")
  assert.equal(built.running.find((r) => r.entityId === "ST-MCP")?.sourceKind, "integration")
  assert.equal(built.running.find((r) => r.entityId === "ST-PROP")?.sourceKind, "chat")
})

test("#1206 Steve goals sort exceptions-first in running, flag runningHasException, keep decisions in decide, and cap at 3", () => {
  const mkGoal = (id, updated, overrides = {}) => ({
    id,
    text: `Goal ${id}`,
    state: "open",
    item_id: null,
    matter: null,
    due: null,
    due_quote: null,
    due_kind: null,
    due_date: null,
    origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } },
    writer: "steve",
    created: NOW - 10 * MIN,
    updated,
    closed: null,
    kind: "goal",
    assignee: "steve",
    parent: null,
    target_date: null,
    remind_at: null,
    snooze_until: null,
    block_event: null,
    pri: 0,
    star: false,
    recur: null,
    progress: { done: 1, open: 2, dropped: 0, total: 3, pct: 33 },
    goal_summary: {
      goal_id: id,
      done_steps: 1,
      total_steps: 3,
      needs_owner_count: 0,
      stuck_count: 0,
      cancelled_count: 0,
      top_state: { state: "running" },
      preview_step: {
        id: `${id}_s1`,
        text: `Step for ${id}`,
        state: { state: "running" },
        item_id: null,
        waits: [],
        updated_at: updated,
      },
      steps: [],
      ...overrides,
    },
    sources: [],
    people: [],
  })

  const built = buildChatTodoRows({
    now: NOW,
    tz: "Asia/Shanghai",
    projects: [{ id: "proj_1", name: "alpha", path: "/srv/alpha", archived: false }],
    bots: {},
    decisions: [
      {
        id: "dec_goal_1",
        workspace_id: "ws_1",
        item_id: null,
        session_id: null,
        requested_by: "steve",
        kind: "choose",
        subject_type: "goal_proposal",
        subject_id: "gp_1",
        question: { kind: "raw", text: "Approve approach?" },
        context: "",
        options: ["approve"],
        recommended: null,
        status: "open",
        tier: "decide",
        created: NOW - MIN,
        updated: NOW - MIN,
        decided_at: null,
        decided_by: null,
        answer: null,
        space_id: null,
        escalation_count: 0,
      },
    ],
    items: [item({ id: "ST-RUN", t: "Bg item", st: "run", project: "proj_1", dispatching: true, updated: NOW })],
    sessions: [],
    todos: [
      mkGoal("g_normal_1", NOW - 1 * MIN),
      mkGoal("g_normal_2", NOW - 2 * MIN),
      mkGoal("g_needs", NOW - 5 * MIN, { needs_owner_count: 1, top_state: { state: "needs_owner" } }),
      mkGoal("g_stuck", NOW - 6 * MIN, { stuck_count: 1, top_state: { state: "stuck" } }),
      {
        ...mkGoal("g_needs_child_ignored", NOW - 1 * MIN),
        kind: "todo",
        parent: { id: "g_needs", text: "Goal g_needs" },
        goal_summary: undefined,
      },
    ],
  })

  assert.equal(built.runningHasException, true)
  assert.deepEqual(
    built.running.map((r) => r.entityId),
    ["g_stuck", "g_needs", "g_normal_1", "g_normal_2", "ST-RUN"],
  )
  assert.equal(built.decide.length, 1, "open decision stays strictly in decide")
  assert.equal(built.running.find((r) => r.entityId === "g_needs")?.steveGoal?.needsYouCount, 1)
  assert.equal(built.todo.some((r) => r.entityId.startsWith("g_")), false, "Steve goals/steps never enter Mine")

  const snap = applyProjectFilterAndCap(built, { kind: "all" }, new Set(), GROUP_VISIBLE_LIMIT)
  const runningGroup = snap.groups.find((g) => g.id === "running")
  assert.equal(runningGroup.visibleRows.filter((r) => r.steveGoal).length, STEVE_GOALS_VISIBLE_MAX)
  assert.equal(snap.runningHasException, true)
  assert.equal(runningGroup.overflowCount, 1)
})

test("buildChatTodoRows and countActiveItemWork exclude folded digest_batch children", () => {
  const items = [
    item({
      id: "ST-700",
      t: "对话整理 · 12-07",
      st: "run",
      phase: "active",
      src: ["整理", "digest_parent"],
    }),
    item({
      id: "ST-701",
      t: "对话整理 · 第 1 批",
      st: "run",
      phase: "active",
      src: ["整理批次", "digest_batch"],
      parent: { item: "ST-700" },
    }),
    item({
      id: "ST-702",
      t: "对话整理 · 第 2 批",
      st: "done",
      phase: "closed",
      src: ["整理批次", "digest_batch"],
      parent: { item: "ST-700" },
    }),
  ]
  const sessions = [
    session({ id: "s_701", item_id: "ST-701", status: "running", updated: NOW - MIN }),
  ]

  const built = buildChatTodoRows({
    now: NOW,
    projects: [],
    bots: {},
    decisions: [],
    items,
    sessions,
    todos: [],
  })
  assert.deepEqual(
    built.idle.map((r) => r.entityId),
    ["ST-700"],
  )
  assert.equal(built.running.length, 0)
  assert.equal(built.doneToday.length, 0)

  const counts = countActiveItemWork({ items, sessions, decisions: [], now: NOW })
  assert.deepEqual(counts, { running: 1, waiting: 0 })
})
