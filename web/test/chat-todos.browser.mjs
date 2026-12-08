// Browser smoke for UX v2 Phase 1 C1 (Chat left global todos pane): 4 status groups, gray two-letter
// project tags, source icons for unattached items, project filter menu (fixed alphabetical order, bounded
// inside the left column), urgent cross-project fold lines, bottom hidden summary, rail badge invariance,
// reload filter persistence, per-group collapse at N=5, Done Today drawer, inline QuickAdd, en locale, and mobile layout.
// Runs against synthetic Hub responses only; optional STEVE_TEST_SHOTS writes local comparison screenshots.
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS || ""
if (shots) await mkdir(shots, { recursive: true })

const SSE_CONNECT_TIMEOUT_MS = 12_000
const sseClients = new Set()
const sseClientWaiters = []
let sseRev = 1
const pushPatch = (ops, wsId = "ws_1") => {
  const rev = ++sseRev
  const frame = `id: ep1:${rev}\ndata: ${JSON.stringify({ type: "patch", ws: wsId, ops, rev })}\n\n`
  for (const res of sseClients) res.write(frame)
  return rev
}
const sseServer = createServer((req, res) => {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" })
  res.write(": keepalive\n\n")
  sseClients.add(res)
  while (sseClientWaiters.length > 0) sseClientWaiters.shift()()
  req.on("close", () => sseClients.delete(res))
})
await new Promise((r) => sseServer.listen(0, "127.0.0.1", r))
const ssePort = sseServer.address().port

async function waitForSseClient(timeoutMs = SSE_CONNECT_TIMEOUT_MS) {
  if (sseClients.size > 0) return
  await new Promise((resolve, reject) => {
    const onConnect = () => {
      clearTimeout(timer)
      resolve()
    }
    const timer = setTimeout(() => {
      const idx = sseClientWaiters.indexOf(onConnect)
      if (idx !== -1) sseClientWaiters.splice(idx, 1)
      reject(new Error(`SSE stream did not connect within ${timeoutMs} ms`))
    }, timeoutMs)
    sseClientWaiters.push(onConnect)
  })
}

async function readWorkSummaryVersion(page) {
  return page.evaluate(async () => {
    const { workSummaryVersion } = await import("/src/running-pill.tsx")
    return workSummaryVersion()
  })
}

async function waitForPatchRows(page, rev, rowKeys) {
  await page.waitForFunction(
    async ({ rev, rowKeys }) => {
      const { table } = await import("/src/data/sync.ts")
      const { rows } = table()
      return rowKeys.every((key) => (rows.get(key)?.rev ?? 0) >= rev)
    },
    { rev, rowKeys },
  )
}

async function waitForPaint(page) {
  await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
}

const TZ = "Asia/Shanghai"
const at = (h, m) => Date.UTC(2026, 11, 6, h - 8, m, 0)
const NOW = at(9, 41)

const ws = { id: "ws_1", name: "Acme Engineering", description: "", item_prefix: "ST", sort: 0, created: 0, role: "owner" }
const projects = [
  { id: "proj_we", workspace_id: "ws_1", name: "website", description: "Marketing site", device_id: "dev_1", path: "/srv/website", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
  { id: "proj_ba", workspace_id: "ws_1", name: "billing-api", description: "Payments & reconciliation", device_id: "dev_1", path: "/srv/billing-api", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
  { id: "proj_oh", workspace_id: "ws_1", name: "ops-handbook", description: "OnCall runbooks", device_id: "dev_1", path: "/srv/ops-handbook", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
]
const bots = [
  { id: "steve", name: "Steve", role: "Assistant", main: true, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_1"] },
  { id: "bot_codex", name: "Codex", role: "Engineer", main: false, harness: "codex", model: "gpt-5", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_1"] },
  { id: "bot_claude", name: "Claude Code", role: "Engineer", main: false, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_1"] },
]

const baseDecisions = [
  { id: "dec_rate", ws: "ws_1", kind: "ask", subject_type: "item", subject_id: "ST-201", item_id: "ST-201", session_id: null, question: { kind: "raw", text: "两个方案，等你选" }, draft: "", options: ["按商户限流", "按来源 IP 限流"], status: "open", result: null, requested_by: "steve", created: NOW - 1 * 60_000, resolved: null, undo_until: null, space_id: null, tier: "decide", folded: null, revision: 1 },
  { id: "dec_win", ws: "ws_1", kind: "approve", subject_type: "chan_message", subject_id: "cm_win", item_id: null, session_id: null, question: { kind: "raw", text: "下周三变更窗口" }, draft: "下周三 15:30 之后都可以", options: ["send", "no"], status: "open", result: null, requested_by: "steve", created: NOW - 11 * 60_000, resolved: null, undo_until: null, space_id: "sp_db_sre", tier: "decide", folded: null, revision: 1 },
  { id: "dec_pr", ws: "ws_1", kind: "approve", subject_type: "release", subject_id: "rel_204", item_id: "ST-204", session_id: "sess_pr", question: { kind: "raw", text: "PR #204 等你批准" }, draft: "", options: ["approve"], status: "open", result: null, requested_by: "bot_codex", created: NOW - 32 * 60_000, resolved: null, undo_until: null, space_id: null, tier: "decide", folded: null, revision: 1 },
  { id: "dec_fold", ws: "ws_1", kind: "propose", subject_type: "party_merge", subject_id: "mp_1", item_id: null, session_id: null, question: { kind: "key", template: { code: "party_merge", handle: "alex.work@example.test", into_name: "Alex", reason: { code: "external_handle_match", name: "Alex" }, from: { party_id: "ct_alex_from", name: "Alex", email: "alex.work@example.test" }, into: { party_id: "ct_alex_me", name: "Alex", org: "Acme", email: "alex@acme.example" } } }, draft: "", options: ["merge", "not_same"], status: "open", result: null, requested_by: "steve", created: NOW - 45 * 60_000, resolved: null, undo_until: null, space_id: null, tier: "folded", folded: "low_priority", revision: 1 },
]

const baseItems = [
  { id: "ST-201", ws: "ws_1", no: 201, title: "退款接口限流方案", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: ["decision"], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "steve", source: "chat", created: NOW - 50 * 60_000, updated: NOW - 1 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
  { id: "ST-204", ws: "ws_1", no: 204, title: "订单导出分页", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: ["decision"], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_codex", source: "chat", created: NOW - 40 * 60_000, updated: NOW - 32 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
  { id: "ST-205", ws: "ws_1", no: 205, title: "修复对账任务凌晨超时", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "high", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_claude", source: "chat", created: NOW - 10 * 60_000, updated: NOW - 5 * 60_000, goals: 1, tags: [], plan_done: 3, plan_total: 5, detail_stamp: 0, has_branch: true },
  // ST-206 & ST-207 stay active (subtasks / live session) so running shows zero "没有在运行".
  { id: "ST-206", ws: "ws_1", no: 206, title: "和财务对齐预算", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: ["workflow"], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: null, bot_id: "steve", source: "sched", created: NOW - 25 * 60_000, updated: NOW - 21 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
  { id: "ST-207", ws: "ws_1", no: 207, title: "Q4 OnCall 复盘要点", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_oh", bot_id: "bot_codex", source: "chat", created: NOW - 15 * 60_000, updated: NOW - 6 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
  { id: "ST-208", ws: "ws_1", no: 208, title: "官网定价页改版", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_we", bot_id: "bot_codex", source: "chat", created: NOW - 45 * 60_000, updated: NOW - 41 * 60_000, goals: 1, tags: [], plan_done: 2, plan_total: 4, detail_stamp: 0, has_branch: false },
  { id: "ST-190", ws: "ws_1", no: 190, title: "修复流水回调幂等键", state: { kind: "closed", outcome: "finished", by: "steve" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_codex", source: "chat", created: at(8, 30), updated: at(9, 10), goals: 1, tags: [], plan_done: 3, plan_total: 3, detail_stamp: 0, has_branch: false },
  { id: "ST-191", ws: "ws_1", no: 191, title: "更新值班故障升级路径", state: { kind: "closed", outcome: "finished", by: "steve" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_oh", bot_id: "steve", source: "chat", created: at(8, 10), updated: at(9, 25), goals: 1, tags: [], plan_done: 2, plan_total: 2, detail_stamp: 0, has_branch: false },
  { id: "ST-192", ws: "ws_1", no: 192, title: "汇总周报重点", state: { kind: "closed", outcome: "finished", by: "steve" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: null, bot_id: "steve", source: "mail", created: at(8, 0), updated: at(9, 32), goals: 1, tags: [], plan_done: 1, plan_total: 1, detail_stamp: 0, has_branch: false },
]

const baseSessions = [
  { id: "sess_claude", ws: "ws_1", no: 12, item_id: "ST-205", bot_id: "bot_claude", harness: "claude", model: "claude-opus-4", cwd: "/srv/billing-api", title: "修复对账任务凌晨超时", status: "running", created: NOW - 5 * 60_000, updated: NOW - 5 * 60_000, readonly: false, busy: true, queued: 0 },
  { id: "sess_oncall", ws: "ws_1", no: 13, item_id: "ST-207", bot_id: "bot_codex", harness: "codex", model: "gpt-5", cwd: "/srv/ops-handbook", title: "Q4 OnCall 复盘要点", status: "running", created: NOW - 6 * 60_000, updated: NOW - 6 * 60_000, readonly: false, busy: true, queued: 0 },
  { id: "sess_web", ws: "ws_1", no: 14, item_id: "ST-208", bot_id: "bot_codex", harness: "codex", model: "gpt-5", cwd: "/srv/website", title: "官网定价页改版", status: "running", created: NOW - 41 * 60_000, updated: NOW - 41 * 60_000, readonly: false, busy: true, queued: 0 },
  { id: "sess_pr", ws: "ws_1", no: 11, item_id: "ST-204", bot_id: "bot_codex", harness: "codex", model: "gpt-5", cwd: "/srv/billing-api", title: "订单导出分页", status: "idle", created: NOW - 35 * 60_000, updated: NOW - 32 * 60_000, readonly: false, busy: false, queued: 0 },
]

const baseTodos = [
  { id: "td_1", text: "看 OnCall 交接文档", state: "open", item_id: null, matter: null, due: at(15, 0), due_quote: null, due_kind: "time", due_date: null, origin: { kind: "requested", by: "owner" }, writer: "u1", created: at(8, 0), updated: at(8, 0), closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 2, star: false, recur: null, progress: null, sources: [{ conv: "calendar:work", message: "1", name: "日程", href: "#/calendar", excerpt: null }], people: [] },
  { id: "td_2", text: "回复李娜的架构评审邀请", state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: "date", due_date: "2026-12-06", origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } }, writer: "steve", created: at(8, 10), updated: at(8, 10), closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 1, star: false, recur: null, progress: null, sources: [{ conv: "mail_thread:m_arch", message: "2", name: "邮件", href: "#/mail/t/m_arch", excerpt: null }], people: [] },
  { id: "td_3", text: "交 Q1 招聘计划", state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: "date", due_date: "2026-12-07", origin: { kind: "requested", by: "owner" }, writer: "u1", created: at(8, 20), updated: at(8, 20), closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 0, star: false, recur: null, progress: null, sources: [{ conv: "doc:weekly", message: "3", name: "周会纪要", href: null, excerpt: null }], people: [] },
  { id: "td_4", text: "确认值班排班表", state: "open", item_id: null, matter: null, due: Date.UTC(2026, 11, 7, 8 - 8, 30, 0), due_quote: null, due_kind: "time", due_date: null, origin: { kind: "requested", by: "owner" }, writer: "u1", created: at(8, 25), updated: at(8, 25), closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 1, star: false, recur: null, progress: null, sources: [{ conv: "calendar:work", message: "4", name: "日程", href: "#/calendar", excerpt: null }], people: [] },
  { id: "td_done1", text: "确认预发环境配额", state: "done", item_id: "ST-190", matter: null, due: null, due_quote: null, due_kind: null, due_date: "2026-12-06", origin: { kind: "requested", by: "owner" }, writer: "u1", created: at(7, 30), updated: at(9, 15), closed: at(9, 15), kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 0, star: false, recur: null, progress: null, sources: [], people: [] },
]

const chatMessages = [
  { id: "m1", ws: "ws_1", author: "me", text: "昨晚对账任务又超时了，看下什么原因，能修就直接修。", item_id: "ST-205", created: NOW - 8 * 60_000, meta: null },
  {
    id: "m2",
    ws: "ws_1",
    author: "steve",
    text: "这周第三次了。凌晨 2 点那次对账跑了 **47 分钟**，慢在第 3 步按页串行拉取渠道流水。\n\n我让 Claude Code 改成并发拉取并加上退避重试，测完回来找你。",
    item_id: "ST-205",
    created: NOW - 7 * 60_000,
    meta: { steps: { tools: [], ms: 8200 } },
  },
  { id: "m3", ws: "ws_1", author: "steve", text: "退款接口限流的两个方案原型压测已完成，可以在决策面板定下要上线的版本。", item_id: "ST-201", created: NOW - 1 * 60_000, meta: null },
]

const errors = []

async function openChat({
  lang = "zh-CN",
  theme = "light",
  width = 1512,
  height = 982,
  railPref = "0",
  todosSeed = baseTodos,
  extraItems = [],
  sessionsSeed = baseSessions,
  digestBot = { schedule_id: "sched_digest", digest_state: { state: "running" } },
  workspaceRole = "owner",
  shellOwner = true,
  attentionSince = {
    seen_at: NOW,
    now: NOW,
    away_ms: 0,
    show: false,
    done_count: 0,
    new_todos_count: 0,
    inferred_todos_count: 0,
    new_decisions_count: 0,
  },
  onSinceRoute = null,
  calendarEvents = [],
  calendarConnected = true,
  enableSse = false,
  initScript = null,
  initArg = null,
  hash = "/#/",
} = {}) {
  const todos = todosSeed.map((x) => ({ ...x }))
  const itemsPayload = [...baseItems, ...extraItems]
  const addedTodos = []
  const todoStateRequests = []
  const seenRequests = []
  const digestBotRequests = []
  const context = await browser.newContext({
    viewport: { width, height },
    colorScheme: theme,
    reducedMotion: "reduce",
    locale: lang,
    timezoneId: TZ,
  })
  const page = await context.newPage()
  page.setDefaultTimeout(12_000)
  await page.clock.setFixedTime(NOW)
  page.on("pageerror", (e) => errors.push(e.message))

  await page.addInitScript(({ lang, theme, railPref }) => {
    localStorage.setItem("steve-lang", lang)
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", theme)
    if (railPref === "unset") localStorage.removeItem("steve-chat-rail")
    else localStorage.setItem("steve-chat-rail", railPref)
  }, { lang, theme, railPref })
  if (initScript) await page.addInitScript(initScript, initArg)

  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request(), url = new URL(req.url()), path = url.pathname
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})
    if (path === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
    if (path === "/api/shell") {
      return json({
        version: "0.4.12",
        web_version: "0.4.12",
        owner: shellOwner,
        update: null,
        workspace: { ...ws, role: workspaceRole },
        workspaces: [{ ...ws, role: workspaceRole }],
        bots,
        allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: ["ws_1"] })),
        projects,
        tags: [],
        tagUses: {},
        settings: { theme, onboard: "done" },
        devices: [],
        runtimes: [],
        notifications: [],
        notifySeen: 0,
      })
    }
    if (path === "/api/snapshot") {
      return json({
        epoch: "ep1",
        rev: 1,
        cursor: "1",
        views: {
          decision: baseDecisions,
          item: itemsPayload,
          session: sessionsSeed,
          message: { views: chatMessages, next: null, rev: 1 },
        },
      })
    }
    if (path === "/api/views") return json({ rev: 1, views: [], missing: [] })
    if (path === "/api/stream") {
      if (enableSse) return route.continue({ url: `http://127.0.0.1:${ssePort}${url.pathname}${url.search}` })
      return
    }
    if (path === "/api/me") return json({ user: { id: "u1", name: "Alex Lin", email: "alex@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
    if (path === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (path === "/api/plugins/themes") return json({ themes: [] })
    if (path === "/api/summary") return json({ ws: "ws_1", workspace_name: ws.name, thinking: false, hold: null })
    if (path === "/api/notifications") return json([])
    if (path === "/api/conversations/channels") return json({ channels: [] })
    if (path === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (path === "/api/calendar/sources") return json([])
    if (path === "/api/calendar/events") {
      return json({
        range: { from: "2026-12-06 00:00", to: "2026-12-07 24:00", tz: TZ, from_ms: 0, to_ms: 0 },
        events: calendarEvents,
        calendars: calendarConnected ? [{ id: "cal_work", name: "Work", scope: "mine", color: "#3b82f6", state: "ok", as_of: null, error: null }] : [],
      })
    }
    if (path === "/api/digest/bot") {
      digestBotRequests.push({ method: req.method() })
      return json({ template: "", diagnostics: [], ...digestBot })
    }
    if (path === "/api/me/attention/since") {
      if (onSinceRoute) return onSinceRoute(route, json)
      return json(attentionSince)
    }
    if (path === "/api/me/attention/seen" && req.method() === "PUT") {
      seenRequests.push({ method: req.method() })
      return json({ seen_at: NOW })
    }
    if (path === "/api/settings/models") {
      return json({
        steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null },
        harnesses: [],
        max: 3,
        purposes: [],
        agents: [],
      })
    }
    if (path === "/api/digest/todos" && req.method() === "GET") return json({ todos })
    if (path.startsWith("/api/digest/todos/") && req.method() === "GET") {
      const id = decodeURIComponent(path.split("/").pop() || "")
      const found = todos.find((x) => x.id === id)
      return found ? json({ ...found, children: todos.filter((x) => x.parent?.id === id), items: [] }) : json({ error: "not_found" }, 404)
    }
    if (path === "/api/digest/todos" && req.method() === "POST") {
      const body = req.postDataJSON()
      const created = {
        id: `td_new_${todos.length + 1}`,
        text: body.text,
        state: "open",
        item_id: null,
        matter: null,
        due: body.due ?? null,
        due_quote: null,
        due_kind: body.due ? "time" : body.due_date ? "date" : null,
        due_date: body.due_date ?? null,
        origin: { kind: "requested", by: "owner" },
        writer: "u1",
        created: NOW,
        updated: NOW,
        closed: null,
        kind: body.kind ?? "todo",
        parent: null,
        target_date: null,
        remind_at: null,
        snooze_until: null,
        block_event: null,
        pri: body.pri ?? 0,
        star: false,
        recur: null,
        progress: null,
        sources: [],
        people: [],
      }
      todos.unshift(created)
      addedTodos.push(body)
      return json({ id: created.id, change: `chg_${todos.length}` })
    }
    if (path.startsWith("/api/digest/todos/") && req.method() === "POST") {
      const id = path.split("/").pop()
      const body = req.postDataJSON()
      todoStateRequests.push({ id, ...body })
      const found = todos.find((x) => x.id === id)
      if (found) {
        found.state = body.state
        found.closed = body.state === "done" ? NOW : null
        found.updated = NOW
      }
      return json({ ok: true, change: `chg_${id}`, next: null })
    }
    if (path === "/api/system/web-perf") return json({ ok: true })
    return json({ error: "fixture" }, 404)
  })

  await page.goto(base + hash)
  if (hash === "/#/") await page.locator("[data-chat-page]").waitFor()
  else await page.locator("[data-slot=sidebar]").waitFor()
  return { context, page, addedTodos, todoStateRequests, seenRequests, digestBotRequests }
}

try {
  // 1. Desktop zh-CN (1512, collapsed rail BY DEFAULT with zero cookies): 4 groups, zero "没有在运行",
  // ItemRef has no trailing middot, lazy Markdown finishes rendering, filter menu, reload persistence
  {
    const { context, page, addedTodos } = await openChat({ width: 1512, height: 982, theme: "light" })
    try {
      assert.equal(
        await page.locator("[data-slot=sidebar]").getAttribute("data-state"),
        "collapsed",
        "Chat page must default to collapsed icon rail without preset cookie",
      )
      assert.equal(await page.evaluate(() => document.cookie), "", "initial Chat load must not set cookies")
      const pane = page.locator("[data-chat-todos]")
      await pane.waitFor()
      // `#1205` single-placement: today's td_1 & td_2 appear in Today · next (since rail=0), never in Left.Mine; td_3 & td_4 appear in Left.Mine
      await pane.locator('[data-chat-todo-row="todo:td_3"]').waitFor()
      assert.equal(await pane.locator('[data-chat-todos-group="todo"] [data-chat-todo-row="todo:td_1"]').count(), 0, "td_1 due today belongs in Today, not Mine")
      assert.equal(await pane.locator('[data-chat-todos-group="todo"] [data-chat-todo-row="todo:td_2"]').count(), 0, "td_2 due today belongs in Today, not Mine")
      await pane.locator('[data-chat-todos-today-next-row="td:td_1"]').waitFor()
      await pane.locator('[data-chat-todos-today-next-row="td:td_2"]').waitFor()
      // Wait for lazy markdown chunk so "**47 分钟**" renders bold deterministically.
      await page.locator('[data-chat-page] [data-streamdown="strong"]').first().waitFor()
      await page.evaluate(() => document.fonts.ready)

      // 4 groups and expected counts + icon rail items badge parity; Running starts collapsed
      assert.equal((await pane.locator('[data-chat-todos-group-count="decide"]').innerText()).trim(), "3")
      assert.equal((await pane.locator('[data-chat-todos-group-count="todo"]').innerText()).trim(), "2")
      assert.equal((await pane.locator('[data-chat-todos-group-count="running"]').innerText()).trim(), "4")
      assert.equal(await pane.locator('[data-chat-todos-group="running"] [data-chat-todo-row]').count(), 0, "Running starts collapsed by default")
      assert.equal((await page.locator('[data-nav-count="items"]').innerText()).trim(), "4")
      assert.equal((await pane.locator('[data-chat-todos-done-count]').innerText()).trim(), "4")

      // Expand Running to inspect project tags BA, OH, WE and active subtitles (zero "没有在运行")
      await pane.locator('[data-chat-todos-group-toggle="running"]').click()
      await pane.locator('[data-chat-todo-row="item:ST-205"]').waitFor()
      const paneText = await pane.innerText()
      for (const expected of ["BA", "OH", "WE", "billing-api", "ops-handbook", "website", "日程", "周会纪要", "正在做", "等子任务完成"]) {
        assert.ok(paneText.includes(expected), `missing ${expected} in pane`)
      }
      assert.ok(!paneText.includes("没有在运行"), "running group must never show 没有在运行")

      // Chat ItemRef subtitles omit trailing middot when progress is empty
      for (const id of ["ST-205", "ST-201"]) {
        const refText = (await page.locator(`[data-item-ref="${id}"]`).innerText()).trim()
        assert.doesNotMatch(refText, /·\s*$/m, `${id} ItemRef must not end with trailing middot`)
      }

      if (shots) await page.screenshot({ path: `${shots}/1512-light.png`, animations: "disabled" })

      // Open filter menu: stays strictly inside left column and lists projects alphabetically
      await pane.locator("[data-chat-todos-filter-trigger]").click()
      const menu = pane.locator("[data-chat-todos-filter-menu]")
      await menu.waitFor()
      const paneBox = await pane.boundingBox()
      const menuBox = await menu.boundingBox()
      const paneRight = paneBox.x + paneBox.width
      const menuRight = menuBox.x + menuBox.width
      assert.ok(menuRight <= paneRight + 1, `menu (${menuRight}) must stay inside left column (${paneRight})`)

      const options = await menu.locator('[role="menuitemradio"]').allInnerTexts()
      assert.ok(options[0].includes("全部项目"))
      assert.ok(options[1].includes("billing-api"))
      assert.ok(options[2].includes("ops-handbook"))
      assert.ok(options[3].includes("website"))
      assert.ok(options[4].includes("不属于项目") && options[4].includes("日程、邮件、聊天和会议纪要里来的"))

      if (shots) await page.screenshot({ path: `${shots}/1512-filtermenu-light.png`, animations: "disabled" })

      // Select billing-api: decide urgent folds, zero-match todo omits count & shows emptyFiltered, hidden summary appears, badge and Done Today stay invariant
      await menu.locator('[data-filter-option="project:proj_ba"]').click()
      await menu.waitFor({ state: "detached" })
      assert.ok((await pane.locator("[data-chat-todos-filter-trigger]").innerText()).includes("billing-api"))
      assert.equal((await pane.locator('[data-chat-todos-group-count="decide"]').innerText()).trim(), "2 · 另 1")
      assert.equal(await pane.locator('[data-chat-todos-group-count="todo"]').count(), 0, "zero-match todo group must omit 0 count")
      await pane.locator("[data-chat-todos-empty]").waitFor()
      assert.equal((await pane.locator('[data-chat-todos-group-count="running"]').innerText()).trim(), "1")
      assert.equal((await page.locator("[data-inbox-badge]").innerText()).trim(), "3", "icon rail badge must ignore project filter")
      assert.equal((await pane.locator("[data-chat-todos-done-count]").innerText()).trim(), "4", "done today count stays global")

      const decideFold = pane.locator('[data-chat-todos-urgent-fold="decide"]')
      assert.ok((await decideFold.innerText()).includes("另有 1 件：下周三变更窗口"))
      assert.equal(await pane.locator('[data-chat-todos-urgent-fold="todo"]').count(), 0, "Left.Mine carries no urgent fold")

      const hiddenFooter = pane.locator("[data-chat-todos-hidden]")
      assert.ok((await hiddenFooter.innerText()).includes("另 5 条没显示：其他项目\u00A02 · 不属于项目\u00A03"))

      if (shots) await page.screenshot({ path: `${shots}/1512-filter-light.png`, animations: "disabled" })

      // Clicking urgent fold expands hidden urgent rows inline
      await decideFold.click()
      await pane.locator('[data-chat-todos-urgent-expanded="decide"] [data-chat-todo-row="decision:dec_win"]').waitFor()

      // Reload persists selected project filter in active session!
      await page.reload()
      await pane.locator('[data-chat-todo-row="decision:dec_rate"]').waitFor()
      assert.equal(await pane.locator("[data-chat-todos-filter-trigger]").getAttribute("data-filter-kind"), "project")
      assert.ok((await pane.locator("[data-chat-todos-filter-trigger]").innerText()).includes("billing-api"))
      assert.equal((await page.locator("[data-inbox-badge]").innerText()).trim(), "3")

      // Switch to 不属于项目, then clear via ×
      await pane.locator("[data-chat-todos-filter-trigger]").click()
      await pane.locator('[data-filter-option="none"]').click()
      assert.equal(await pane.locator("[data-chat-todos-filter-trigger]").getAttribute("data-filter-kind"), "none")
      assert.equal((await pane.locator('[data-chat-todos-group-count="todo"]').innerText()).trim(), "2")
      await pane.locator("[data-chat-todos-filter-clear]").click()
      assert.equal(await pane.locator("[data-chat-todos-filter-trigger]").getAttribute("data-filter-kind"), "all")
      assert.equal((await pane.locator('[data-chat-todos-group-count="running"]').innerText()).trim(), "4")

      // MF-4: Keyboard navigation, focus restoration, and visible focus rings on filter trigger/menu/clear/rows
      const triggerBtn = pane.locator("[data-chat-todos-filter-trigger]")
      await triggerBtn.focus()
      await page.keyboard.press("Enter")
      await menu.waitFor()
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("role")), "menuitemradio", "opening filter menu moves focus to first/checked menuitemradio")
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("data-filter-option")), "all")
      await page.keyboard.press("ArrowDown")
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("data-filter-option")), "project:proj_ba")
      await page.keyboard.press("End")
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("data-filter-option")), "none")
      await page.keyboard.press("Home")
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("data-filter-option")), "all")
      await page.keyboard.press("ArrowDown")
      await page.keyboard.press("Enter")
      await menu.waitFor({ state: "detached" })
      assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-chat-todos-filter-trigger")), true, "selecting filter option restores focus to trigger button")

      await page.keyboard.press("Tab")
      assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-chat-todos-filter-clear")), true, "Tab moves onto filter clear button")
      const clearRing = await page.locator("[data-chat-todos-filter-clear]").evaluate((el) => getComputedStyle(el).boxShadow)
      assert.notEqual(clearRing, "none", "clear button shows visible focus ring on Tab")
      await page.keyboard.press("Enter")
      assert.equal(await pane.locator("[data-chat-todos-filter-trigger]").getAttribute("data-filter-kind"), "all")
      assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-chat-todos-filter-trigger")), true, "clearing filter restores focus to trigger button")

      await page.keyboard.press("ArrowUp")
      await menu.waitFor()
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("data-filter-option")), "none")
      await page.keyboard.press("Escape")
      await menu.waitFor({ state: "detached" })
      assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-chat-todos-filter-trigger")), true, "Escape closes menu and restores focus to trigger button")

      const searchRingOk = await page.evaluate(() => {
        const trigger = document.querySelector("[data-chat-todos-filter-trigger]")
        return getComputedStyle(trigger).boxShadow !== "none"
      })
      assert.equal(searchRingOk, true, "keyboard-focused filter trigger has visible focus ring")
      await page.locator('[data-chat-todos-add]').focus()
      await page.keyboard.press("Tab") // search
      await page.keyboard.press("Tab") // first group toggle
      await page.keyboard.press("Tab") // first row link
      const focusedRowRing = await page.evaluate(() => {
        const a = document.activeElement
        const overlay = a?.querySelector('span[aria-hidden]')
        return Boolean(a && a.tagName === "A" && overlay && getComputedStyle(overlay).boxShadow !== "none")
      })
      assert.equal(focusedRowRing, true, "Tab onto todo row link reveals visible focus ring")

      // Done Today drawer toggles cleanly (capped at DONE_VISIBLE_MAX=3 until expanded)
      assert.equal(await pane.locator("[data-chat-todos-done-list]").count(), 0, "Done today starts collapsed")
      await pane.locator("[data-chat-todos-done-toggle]").click()
      const doneList = pane.locator("[data-chat-todos-done-list]")
      await doneList.waitFor()
      assert.equal(await doneList.locator("[data-chat-todo-row]").count(), 3)
      await pane.locator('[data-chat-todos-overflow="done"]').click()
      assert.equal(await doneList.locator("[data-chat-todo-row]").count(), 4)
      await pane.locator("[data-chat-todos-done-toggle]").click()
      await doneList.waitFor({ state: "detached" })

      // Inline QuickAdd adds a todo
      await pane.locator("[data-chat-todos-add]").click()
      const quickInput = pane.locator("[data-chat-todos-quickadd] [data-quick-input]")
      await quickInput.fill("明天 14:00 核对灰度指标")
      await quickInput.press("Enter")
      await pane.locator('[data-chat-todo-row="todo:td_new_6"]').waitFor()
      assert.equal(addedTodos.length, 1)
    } finally {
      await context.close()
    }
  }

  // 2. Per-group cap N=5 & "另有 N 条没显示" expand/collapse
  {
    const manyTodos = Array.from({ length: 7 }, (_, i) => ({
      id: `td_cap_${i}`,
      text: `核对账单分片 #${i + 1}`,
      state: "open",
      item_id: "ST-205",
      matter: null,
      due: at(10 + i, 0) + 2 * 24 * 60 * 60_000,
      due_quote: null,
      due_kind: "time",
      due_date: null,
      origin: { kind: "requested", by: "owner" },
      writer: "u1",
      created: NOW - (i + 1) * 60_000,
      updated: NOW - (i + 1) * 60_000,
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
    }))
    const { context, page } = await openChat({ width: 1512, height: 982, todosSeed: manyTodos })
    try {
      const pane = page.locator("[data-chat-todos]")
      await pane.locator('[data-chat-todos-overflow="todo"]').waitFor()
      assert.equal(await pane.locator('[data-chat-todos-group="todo"] [data-chat-todo-row]').count(), 5)
      assert.ok((await pane.locator('[data-chat-todos-overflow="todo"]').innerText()).includes("展开其余 2 条"))
      await pane.locator('[data-chat-todos-overflow="todo"]').click()
      assert.equal(await pane.locator('[data-chat-todos-group="todo"] [data-chat-todo-row]').count(), 7)
      await pane.locator('[data-chat-todos-overflow="todo"]').click()
      assert.equal(await pane.locator('[data-chat-todos-group="todo"] [data-chat-todo-row]').count(), 5)
    } finally {
      await context.close()
    }
  }

  // 3. Dark theme (1512), compact desktop (1280 light + dark), mobile (390 light + dark), English locale
  for (const [width, height, theme, shot] of [
    [1512, 982, "dark", "1512-dark.png"],
    [1280, 800, "light", "1280-light.png"],
    [1280, 800, "dark", "1280-dark.png"],
    [390, 844, "light", "390-light.png"],
    [390, 844, "dark", "390-dark.png"],
  ]) {
    const { context, page } = await openChat({ width, height, theme })
    try {
      if (width >= 1024) {
        await page.locator("[data-chat-todos]").waitFor()
        assert.equal(await page.locator("[data-chat-todos]").isVisible(), true)
        assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "collapsed")
      } else {
        assert.equal(await page.locator("[data-chat-todos]").isVisible(), false, "desktop left aside stays hidden on mobile")
        const mobileStack = page.locator("[data-mobile-attention-stack]")
        await mobileStack.waitFor()
        assert.equal(await mobileStack.isVisible(), true, "mobile renders single-column attention stack above chat")
        const stackTop = await mobileStack.evaluate((el) => el.getBoundingClientRect().top)
        const chatTop = await page.locator("[data-chat-scroll]").evaluate((el) => el.getBoundingClientRect().top)
        assert.ok(stackTop <= chatTop + 1, "mobile attention stack sits above conversation")
        const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
        assert.equal(overflow, 0, "no mobile horizontal overflow")
      }
      await page.locator('[data-chat-page] [data-streamdown="strong"]').first().waitFor()
      await page.evaluate(() => document.fonts.ready)
      if (shots) await page.screenshot({ path: `${shots}/${shot}`, animations: "disabled" })
    } finally {
      await context.close()
    }
  }

  // 4. Idle group ("没人在做" / "No one on it") & header without "全部待办": English + zh-CN checks, icon rail badge parity
  {
    const idleItemEn = { id: "ST-209", ws: "ws_1", no: 209, title: "Idle background audit", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "low", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "steve", source: "chat", created: NOW - 90 * 60_000, updated: NOW - 45 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false }
    const { context, page } = await openChat({ lang: "en", width: 1512, height: 982, extraItems: [idleItemEn] })
    try {
      const pane = page.locator("[data-chat-todos]")
      await pane.locator('[data-chat-todo-row="todo:td_3"]').waitFor()
      const headerTxt = await pane.locator("[data-chat-todos-header]").innerText()
      assert.equal(headerTxt.includes("All todos"), false, "header must omit redundant All todos title")
      assert.ok(headerTxt.includes("All projects"), `header must keep All projects filter, got: ${headerTxt}`)
      assert.equal(await pane.locator('[data-chat-todo-row="item:ST-209"]').count(), 0, "idle group starts collapsed by default")
      await pane.locator('[data-chat-todos-group-toggle="running"]').click()
      await pane.locator('[data-chat-todos-group-toggle="idle"]').click()
      await pane.locator('[data-chat-todos-group="idle"] [data-chat-todo-row="item:ST-209"]').waitFor()
      const txt = await pane.innerText()
      for (const word of ["All projects", "Decisions", "My todos", "Steve is working on", "No one on it", "Done today", "All items"]) {
        assert.ok(txt.includes(word), `missing English label ${word}`)
      }
      assert.ok(!txt.includes("Needs pickup"), "legacy Needs pickup label must be removed")
      assert.ok(!txt.includes("Nothing running"), "idle items must not show Nothing running in In progress")
      assert.equal(await pane.locator('[data-chat-todos-group="idle"] [data-chat-todo-row="item:ST-209"]').count(), 1)
      assert.ok((await pane.locator('[data-chat-todo-row="item:ST-209"]').innerText()).includes("No one working on it"))
      assert.equal((await pane.locator('[data-chat-todos-group-count="running"]').innerText()).trim(), "4")
      assert.equal((await pane.locator('[data-chat-todos-group-count="idle"]').innerText()).trim(), "1")
      assert.equal((await page.locator('[data-nav-count="items"]').innerText()).trim(), "5", "sidebar items badge equals running + idle (4 + 1)")
      assert.doesNotMatch(txt, /chatTodos\./)
      await pane.locator('[data-chat-todos-group-toggle="idle"]').click()
      assert.equal(await pane.locator('[data-chat-todo-row="item:ST-209"]').count(), 0, "idle group can be collapsed")
    } finally {
      await context.close()
    }

    const idleItemZh = { id: "ST-209", ws: "ws_1", no: 209, title: "补齐上季对账异常根因", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "low", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "steve", source: "chat", created: NOW - 90 * 60_000, updated: NOW - 45 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false }
    const { context: zhCtx, page: zhPage } = await openChat({ lang: "zh-CN", width: 1512, height: 982, extraItems: [idleItemZh] })
    try {
      const pane = zhPage.locator("[data-chat-todos]")
      await pane.locator('[data-chat-todo-row="todo:td_3"]').waitFor()
      assert.equal(await pane.locator('[data-chat-todos-group="idle"] [data-chat-todo-row="item:ST-209"]').count(), 0, "zh-CN idle group starts collapsed")
      await pane.locator('[data-chat-todos-group-toggle="idle"]').click()
      await pane.locator('[data-chat-todos-group="idle"] [data-chat-todo-row="item:ST-209"]').waitFor()
      const zhHeaderTxt = await pane.locator("[data-chat-todos-header]").innerText()
      assert.equal(zhHeaderTxt.includes("全部待办"), false, "zh-CN header must omit 全部待办")
      assert.ok(zhHeaderTxt.includes("全部项目"), `zh-CN header must keep 全部项目, got: ${zhHeaderTxt}`)
      const idleToggleTxt = await pane.locator('[data-chat-todos-group-toggle="idle"]').innerText()
      assert.ok(idleToggleTxt.includes("没人在做") && !idleToggleTxt.includes("待推进"), `idle group header must say 没人在做, got: ${idleToggleTxt}`)
      const idleRow = pane.locator('[data-chat-todo-row="item:ST-209"]')
      const idleTxt = await idleRow.innerText()
      assert.ok(idleTxt.includes("没人在做"), "zh-CN idle subtitle renders")
      assert.ok(idleTxt.includes("45 分钟") && !idleTxt.includes("刚刚"), "idle time shows stalled duration, never 刚刚")
      assert.equal(await pane.locator('[data-chat-todos-group="idle"] .bg-tertiary\\/70').count(), 1, "idle row renders gray dot")
      assert.equal((await zhPage.locator('[data-nav-count="items"]').innerText()).trim(), "5", "sidebar items badge equals running + idle (4 + 1)")
      // Project filter pill shows project + clear × without 全部待办
      await pane.locator("[data-chat-todos-filter-trigger]").click()
      await zhPage.locator('[data-filter-option="project:proj_ba"]').click()
      await pane.locator("[data-chat-todos-filter-pill]").waitFor()
      assert.ok((await pane.locator("[data-chat-todos-filter-pill]").innerText()).includes("billing-api"))
      await pane.locator("[data-chat-todos-filter-clear]").click()
      await pane.locator('[data-chat-todos-filter-trigger][data-filter-kind="all"]').waitFor()
      await zhPage.locator('[data-chat-page] [data-streamdown="strong"]').first().waitFor()
      await zhPage.evaluate(() => document.fonts.ready)
      if (shots) await zhPage.screenshot({ path: `${shots}/1512-idle-light.png`, animations: "disabled" })
    } finally {
      await zhCtx.close()
    }
  }

  // 5. Chat sidebar session-only expansion: never persists via sidebar_state_chat, resets on reload and route re-entry;
  // other pages remember via sidebar_state, and Settings locks expanded without overwriting sidebar_state
  {
    const { context, page } = await openChat({ width: 1512, height: 982 })
    try {
      const state = () => page.locator("[data-slot=sidebar]").getAttribute("data-state")
      assert.equal(await state(), "collapsed")

      // Expand on Chat via ⌘B -> expands in memory without writing sidebar_state_chat or sidebar_state, resets on reload
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
      assert.doesNotMatch(await page.evaluate(() => document.cookie), /sidebar_state_chat/)
      assert.doesNotMatch(await page.evaluate(() => document.cookie), /(?:^|;\s*)sidebar_state=/)
      await page.reload()
      await page.locator("[data-chat-todos]").waitFor()
      assert.equal(await state(), "collapsed", "reloading Chat resets temporary sidebar expansion to icon rail")

      // Expand on Chat again, leave to #/items (persists collapsed separately), return to Chat -> back to icon rail
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
      await page.locator('[data-nav="items"]').click()
      await page.locator('[data-nav="items"][aria-current="page"]').waitFor()
      assert.equal(await state(), "expanded")
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")
      assert.match(await page.evaluate(() => document.cookie), /(?:^|;\s*)sidebar_state=false/)
      assert.doesNotMatch(await page.evaluate(() => document.cookie), /sidebar_state_chat/)
      await page.locator('[data-nav="chat"]').click()
      await page.locator('[data-nav="chat"][aria-current="page"]').waitFor()
      await page.locator("[data-chat-page]").waitFor()
      assert.equal(await state(), "collapsed", "re-entering Chat defaults back to icon rail")

      // Returning to #/items preserves sidebar_state=false across reload
      await page.locator('[data-nav="items"]').click()
      await page.locator('[data-nav="items"][aria-current="page"]').waitFor()
      assert.equal(await state(), "collapsed", "Items keeps remembered collapsed state")
      await page.reload()
      await page.locator('[data-nav="items"][aria-current="page"]').waitFor()
      assert.equal(await state(), "collapsed", "Items collapsed state survives reload")
    } finally {
      await context.close()
    }

    // Pre-existing stale sidebar_state_chat cookie is ignored; Settings locks expanded without touching sidebar_state, Esc returns to collapsed Chat
    const s2 = await openChat({ width: 1512, height: 982, hash: "/#/items" })
    try {
      const state = () => s2.page.locator("[data-slot=sidebar]").getAttribute("data-state")
      await s2.page.evaluate(() => { document.cookie = "sidebar_state_chat=true; path=/" })
      assert.equal(await state(), "expanded", "Items starts expanded")
      await s2.page.locator('[data-nav="chat"]').click()
      await s2.page.locator('[data-nav="chat"][aria-current="page"]').waitFor()
      await s2.page.locator("[data-chat-page]").waitFor()
      assert.equal(await state(), "collapsed", "stale sidebar_state_chat cookie is ignored on Chat")
      await s2.page.reload()
      await s2.page.locator("[data-chat-todos]").waitFor()
      assert.equal(await state(), "collapsed", "stale sidebar_state_chat cookie is ignored after reload")
      await s2.page.keyboard.press("ControlOrMeta+b")
      await s2.page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
      await s2.page.keyboard.press("g")
      await s2.page.keyboard.press("s")
      await s2.page.locator("[data-settings-sidebar]").waitFor()
      assert.equal(await state(), "expanded", "Settings forces sidebar expanded")
      assert.doesNotMatch(await s2.page.evaluate(() => document.cookie), /(?:^|;\s*)sidebar_state=/)
      await s2.page.keyboard.press("Escape")
      await s2.page.locator('[data-nav="chat"][aria-current="page"]').waitFor()
      await s2.page.locator("[data-chat-page]").waitFor()
      assert.equal(await state(), "collapsed", "leaving Settings restores Chat collapsed rail")
    } finally {
      await s2.context.close()
    }
  }

  // 6. W-MF-1: SSE metadata patches bump workSummaryVersion and update left pane (clock frozen), while heartbeat-only patches keep workSummaryVersion stable
  {
    const standaloneRun = {
      id: "sess_stand_run",
      ws: "ws_1",
      no: 20,
      bot_id: "bot_codex",
      harness: "codex",
      model: "gpt-5",
      cwd: "/srv/website",
      title: "原始独立运行会话",
      status: "running",
      created: NOW - 12 * 60_000,
      updated: NOW - 12 * 60_000,
      readonly: false,
      busy: true,
      queued: 0,
    }
    const { context, page } = await openChat({
      width: 1512,
      height: 982,
      enableSse: true,
      sessionsSeed: [...baseSessions, standaloneRun],
    })
    try {
      const pane = page.locator("[data-chat-todos]")
      await pane.locator('[data-chat-todos-group-toggle="running"]').click()
      await pane.locator('[data-chat-todo-row="item:ST-205"]').waitFor()
      await pane.locator('[data-chat-todo-row="item:ST-206"]').waitFor()
      await pane.locator('[data-chat-todo-row="session:sess_stand_run"]').waitFor()
      await waitForSseClient()
      const beforeMetaWv = await readWorkSummaryVersion(page)

      const st205Updated = { ...baseItems[2], project_id: "proj_we", bot_id: "bot_codex", source: "mail", updated: NOW - 1 * 60_000, revision: 2 }
      const st206Updated = { ...baseItems[3], bot_id: "bot_codex", source: "mail", updated: NOW - 2 * 60_000, revision: 2 }
      const standUpdated = {
        ...standaloneRun,
        title: "改名后的独立运行会话",
        cwd: "/srv/ops-handbook",
        harness: "claude",
        bot_id: "bot_claude",
        model: "claude-opus-4",
      }
      const metaRev = pushPatch([
        { type: "item", op: "upsert", id: "ST-205", view: st205Updated },
        { type: "item", op: "upsert", id: "ST-206", view: st206Updated },
        { type: "session", op: "upsert", id: "sess_stand_run", view: standUpdated },
      ])

      await waitForPatchRows(page, metaRev, ["item:ST-205", "item:ST-206", "session:sess_stand_run"])
      await waitForPaint(page)

      const st205Row = pane.locator('[data-chat-todo-row="item:ST-205"]')
      assert.equal(await st205Row.count(), 1, "item:ST-205 must be rendered immediately after metadata SSE patch")
      assert.equal(await st205Row.getAttribute("data-chat-todo-project-id"), "proj_we")
      assert.ok((await st205Row.innerText()).includes("WE"), `expected WE project tag on item:ST-205, got: ${await st205Row.innerText()}`)

      const st206Row = pane.locator('[data-chat-todo-row="item:ST-206"]')
      assert.equal(await st206Row.count(), 1, "item:ST-206 must be rendered immediately after metadata SSE patch")
      assert.ok((await st206Row.innerText()).includes("邮件"), `expected 邮件 source label on item:ST-206, got: ${await st206Row.innerText()}`)

      const standRow = pane.locator('[data-chat-todo-row="session:sess_stand_run"]')
      assert.equal(await standRow.count(), 1, "session:sess_stand_run must be rendered immediately after metadata SSE patch")
      assert.equal(await standRow.getAttribute("data-chat-todo-project-id"), "proj_oh")
      const standText = await standRow.innerText()
      assert.ok(
        standText.includes("改名后的独立运行会话") && standText.includes("OH") && standText.includes("claude-opus-4"),
        `expected renamed title + OH + claude-opus-4, got: ${standText}`,
      )

      const beforeHeartbeatWv = await readWorkSummaryVersion(page)
      assert.ok(beforeHeartbeatWv > beforeMetaWv, "workSummaryVersion should advance on metadata SSE patch")

      const hbRev = pushPatch([
        {
          type: "session",
          op: "upsert",
          id: "sess_stand_run",
          view: {
            ...standUpdated,
            updated: NOW - 1_000,
            tokens: 9999,
            cost_usd: 0.42,
            used: 4096,
            size: 200000,
            cost: 0.42,
            vitals: { cpu_pct: 12.5, mem_bytes: 104857600, disk_write_bytes: 1024, sampled_at: NOW - 1_000 },
          },
        },
        {
          type: "item",
          op: "upsert",
          id: "ST-205",
          view: { ...st205Updated, detail_stamp: 9, revision: 9, active_operations: 1 },
        },
      ])

      await waitForPatchRows(page, hbRev, ["session:sess_stand_run", "item:ST-205"])
      await waitForPaint(page)
      const afterWv = await readWorkSummaryVersion(page)
      assert.equal(afterWv, beforeHeartbeatWv, "heartbeat-only SSE patch must not bump workSummaryVersion")
    } finally {
      await context.close()
    }
  }

  // 7. W-MF-2 & W-S4: blocked / quota-throwing sessionStorage keeps active filter in-session and resets only after 4h TTL; bottom clear restores focus
  for (const [label, initScript] of [
    [
      "blocked-sessionStorage",
      () => {
        Object.defineProperty(window, "sessionStorage", {
          configurable: true,
          get() {
            throw new DOMException("blocked", "SecurityError")
          },
        })
      },
    ],
    [
      "quota-setItem",
      () => {
        const ss = window.sessionStorage
        const origSetItem = Storage.prototype.setItem
        Storage.prototype.setItem = function (key, value) {
          if (this === ss) throw new DOMException("quota exceeded", "QuotaExceededError")
          return origSetItem.call(this, key, value)
        }
      },
    ],
  ]) {
    const { context, page } = await openChat({ width: 1512, height: 982, initScript })
    try {
      const pane = page.locator("[data-chat-todos]")
      await pane.locator('[data-chat-todo-row="todo:td_3"]').waitFor()

      const trigger = pane.locator("[data-chat-todos-filter-trigger]")
      await trigger.click()
      const menu = pane.locator("[data-chat-todos-filter-menu]")
      await menu.waitFor()
      await menu.locator('[data-filter-option="project:proj_ba"]').click()
      await menu.waitFor({ state: "detached" })
      await page.waitForTimeout(200)
      assert.equal(await trigger.getAttribute("data-filter-kind"), "project", `${label}: filter stays project right after select`)
      assert.ok((await trigger.innerText()).includes("billing-api"), `${label}: trigger shows billing-api`)

      await page.clock.setFixedTime(NOW + 60_000)
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
      await page.waitForTimeout(150)
      assert.equal(await trigger.getAttribute("data-filter-kind"), "project", `${label}: visibilitychange at +1m must not clear active filter`)
      assert.ok((await trigger.innerText()).includes("billing-api"))

      await page.clock.setFixedTime(NOW + 4 * 60 * 60 * 1000 + 60_000)
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
      await page.waitForFunction(
        () => document.querySelector("[data-chat-todos-filter-trigger]")?.getAttribute("data-filter-kind") === "all",
        undefined,
        { timeout: 2000 },
      )

      if (label === "blocked-sessionStorage") {
        // Re-select via menu, then clear via bottom hidden clear button (W-S4 focus return to trigger)
        await trigger.click()
        const menu2 = pane.locator("[data-chat-todos-filter-menu]")
        await menu2.waitFor()
        await menu2.locator('[data-filter-option="project:proj_ba"]').click()
        await menu2.waitFor({ state: "detached" })
        const bottomClear = pane.locator("[data-chat-todos-hidden-clear]")
        await bottomClear.waitFor()
        await bottomClear.focus()
        await page.keyboard.press("Enter")
        await page.waitForFunction(
          () => document.querySelector("[data-chat-todos-filter-trigger]")?.getAttribute("data-filter-kind") === "all",
          undefined,
          { timeout: 2000 },
        )
        assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-chat-todos-filter-trigger")), true, "bottom clear restores focus to trigger")
      }
    } finally {
      await context.close()
    }
  }

  // 8. #1205 P1 Acceptance: Mine unbound/paused states, inferred + multi-account + goal n/m + Not mine, Away banner (>=30m vs <30m), 1066px Today · next
  {
    const { context, page } = await openChat({
      width: 1512,
      height: 982,
      todosSeed: [],
      digestBot: { schedule_id: null, digest_state: { state: "unbound" } },
    })
    try {
      const pane = page.locator("[data-chat-todos]")
      await pane.locator("[data-chat-todos-digest-unbound]").waitFor()
      assert.equal(await pane.locator("[data-chat-todos-digest-setup]").getAttribute("href"), "#/auto/schedules")
    } finally {
      await context.close()
    }

    const pausedCtx = await openChat({
      width: 1512,
      height: 982,
      todosSeed: [],
      digestBot: { schedule_id: "sched_digest", digest_state: { state: "paused", reason: "Schedule disabled" } },
    })
    try {
      const pausedEl = pausedCtx.page.locator("[data-chat-todos-digest-paused]")
      await pausedEl.waitFor()
      assert.ok((await pausedEl.innerText()).includes("Schedule disabled"), "paused Mine state must show pause reason")
    } finally {
      await pausedCtx.context.close()
    }

    const inferredTodo = {
      id: "td_inf_acc",
      text: "补充商户限流压测报告",
      state: "open",
      item_id: null,
      matter: null,
      due: null,
      due_quote: null,
      due_kind: "date",
      due_date: "2026-12-08",
      origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } },
      writer: "bot_digest",
      created: NOW - 20 * 60_000,
      updated: NOW - 20 * 60_000,
      closed: null,
      kind: "todo",
      parent: null,
      target_date: null,
      remind_at: null,
      snooze_until: null,
      block_event: null,
      pri: 1,
      star: false,
      recur: null,
      progress: null,
      sources: [{ conv: "mail_thread:m_ext", message: "1", name: "邮件", href: "#/mail/t/m_ext", excerpt: null, account: { id: "conn_work", label: "Work", adapter: "mail" } }],
      people: [],
    }
    const goalTodo = {
      id: "td_goal_p1",
      text: "Q4 稳定性收口",
      state: "open",
      item_id: null,
      matter: null,
      due: null,
      due_quote: null,
      due_kind: null,
      due_date: null,
      origin: { kind: "requested", by: "owner" },
      writer: "u1",
      created: NOW - 30 * 60_000,
      updated: NOW - 30 * 60_000,
      closed: null,
      kind: "goal",
      parent: null,
      target_date: "2026-12-20",
      remind_at: null,
      snooze_until: null,
      block_event: null,
      pri: 2,
      star: false,
      recur: null,
      progress: { done: 2, total: 5 },
      sources: [],
      people: [],
    }
    const infCtx = await openChat({
      width: 1512,
      height: 982,
      todosSeed: [inferredTodo, goalTodo],
      attentionSince: {
        seen_at: NOW - 2 * 60 * 60_000,
        now: NOW,
        away_ms: 2 * 60 * 60_000,
        show: true,
        done_count: 3,
        new_todos_count: 2,
        inferred_todos_count: 1,
        new_decisions_count: 1,
      },
    })
    try {
      const { page, todoStateRequests, seenRequests } = infCtx
      const pane = page.locator("[data-chat-todos]")
      const infRow = pane.locator('[data-chat-todo-row="todo:td_inf_acc"]')
      await infRow.waitFor()
      await infRow.locator("[data-chat-todo-inferred]").waitFor()
      assert.equal(await infRow.locator("[data-chat-todo-source-link]").getAttribute("href"), "#/mail/t/m_ext")
      assert.equal((await infRow.locator('[data-source-account="conn_work"]').innerText()).trim(), "Work")
      const checkRingClass = await infRow.locator('[data-chat-todo-complete="td_inf_acc"] span').getAttribute("class")
      assert.ok(checkRingClass?.includes("border-dashed"), `expected dashed check border, got: ${checkRingClass}`)

      const goalRow = pane.locator('[data-chat-todo-row="todo:td_goal_p1"]')
      await goalRow.waitFor()
      assert.equal((await goalRow.locator("[data-todo-goal-progress]").innerText()).trim(), "2/5")

      const awayBanner = pane.locator("[data-attention-away]")
      await awayBanner.waitFor()
      const awayText = await awayBanner.innerText()
      assert.ok(awayText.includes("3 件完成") && awayText.includes("2 条新待办（1 条推断）") && awayText.includes("1 件待决定"), `unexpected away text: ${awayText}`)
      await awayBanner.locator("[data-attention-away-dismiss]").click()
      await awayBanner.waitFor({ state: "detached" })
      assert.equal(seenRequests.length, 1, "dismissing away banner must call PUT /api/me/attention/seen")

      await infRow.locator('[data-todo-not-mine="td_inf_acc"]').click()
      await infRow.waitFor({ state: "detached" })
      assert.deepEqual(
        todoStateRequests.map((r) => ({ id: r.id, state: r.state, reason: r.reason })),
        [{ id: "td_inf_acc", state: "dropped", reason: "not_mine" }],
      )
    } finally {
      await infCtx.context.close()
    }

    const shortAwayCtx = await openChat({
      width: 1512,
      height: 982,
      todosSeed: [goalTodo],
      attentionSince: {
        seen_at: NOW - 10 * 60_000,
        now: NOW,
        away_ms: 10 * 60_000,
        show: false,
        done_count: 1,
        new_todos_count: 0,
        inferred_todos_count: 0,
        new_decisions_count: 0,
      },
    })
    try {
      await shortAwayCtx.page.locator('[data-chat-todo-row="todo:td_goal_p1"]').waitFor()
      assert.equal(await shortAwayCtx.page.locator("[data-attention-away]").count(), 0, "away < 30m must stay hidden")
    } finally {
      await shortAwayCtx.context.close()
    }

    const calEvents1066 = [
      { id: "ev_11", meeting_id: "m_11", calendar: { id: "cal_work", name: "Work", scope: "mine", color: "#3b82f6" }, title: "架构对齐", all_day: false, start_ms: at(11, 0), end_ms: at(11, 45), start: "2026-12-06 11:00", end: "2026-12-06 11:45", status: "confirmed", busy_only: false, location: "Room A", version: 1 },
      { id: "ev_13", meeting_id: "m_13", calendar: { id: "cal_work", name: "Work", scope: "mine", color: "#3b82f6" }, title: "容灾演练", all_day: false, start_ms: at(13, 30), end_ms: at(14, 15), start: "2026-12-06 13:30", end: "2026-12-06 14:15", status: "confirmed", busy_only: false, location: "Room B", version: 1 },
      { id: "ev_15", meeting_id: "m_15", calendar: { id: "cal_work", name: "Work", scope: "mine", color: "#3b82f6" }, title: "结算评审", all_day: false, start_ms: at(15, 30), end_ms: at(16, 15), start: "2026-12-06 15:30", end: "2026-12-06 16:15", status: "confirmed", busy_only: false, location: "Zoom", version: 1 },
    ]
    const ctx1066 = await openChat({ width: 1066, height: 800, railPref: "unset", calendarEvents: calEvents1066 })
    try {
      const { page } = ctx1066
      const pane = page.locator("[data-chat-todos]")
      await pane.locator("[data-chat-todos-today-next]").waitFor()
      assert.equal(await page.locator('[data-rail="aside"]').count(), 0, "1066px right rail starts closed")
      const compactCount = await pane.locator("[data-chat-todos-today-next-row]").count()
      assert.equal(compactCount, 2, "1066px Today · next caps compact pointer rows at TODAY_UPCOMING_COMPACT=2")
      await pane.locator("[data-chat-todos-today-next-trigger]").click()
      await page.locator('[data-rail-overlay="true"] [data-chat-right-panel="today"]').waitFor()
    } finally {
      await ctx1066.context.close()
    }

    // Away seen lifecycle:
    // 1) Leave before /since finishes -> 0 PUT /seen;
    // 2) Dismiss + leave fires visibilitychange(hidden) + pagehide -> deduped to 1 PUT /seen with keepalive:true and no signal;
    // 3) Return (visibilitychange -> visible) re-queries /since and re-shows away banner.
    let currentSince = {
      seen_at: NOW - 45 * 60_000,
      now: NOW,
      away_ms: 45 * 60_000,
      show: true,
      done_count: 2,
      new_todos_count: 1,
      inferred_todos_count: 0,
      new_decisions_count: 0,
    }
    let releaseInitialSince = null
    const initialSinceHeld = new Promise((resolve) => {
      releaseInitialSince = resolve
    })
    let sinceCall = 0
    const awayCtx = await openChat({
      width: 1512,
      height: 982,
      onSinceRoute: async (route, json) => {
        sinceCall++
        if (sinceCall === 1) await initialSinceHeld
        return json(currentSince)
      },
      initScript: () => {
        let visState = "visible"
        Object.defineProperty(document, "visibilityState", {
          configurable: true,
          get: () => visState,
        })
        window.__setDocVis = (next) => {
          visState = next
          document.dispatchEvent(new Event("visibilitychange"))
        }
        window.__seenFetchOpts = []
        const origFetch = window.fetch.bind(window)
        window.fetch = (input, init) => {
          const u = typeof input === "string" ? input : input instanceof Request ? input.url : String(input)
          if (u.includes("/api/me/attention/seen")) {
            window.__seenFetchOpts.push({
              method: init?.method ?? "GET",
              keepalive: Boolean(init?.keepalive),
              hasSignal: init?.signal != null,
            })
          }
          return origFetch(input, init)
        }
      },
    })
    try {
      const { page, seenRequests } = awayCtx
      const pane = page.locator("[data-chat-todos]")
      await pane.waitFor()
      // Leave before /since finishes -> must not clobber away cursor.
      await page.evaluate(() => {
        window.__setDocVis("hidden")
        window.dispatchEvent(new Event("pagehide"))
      })
      await page.waitForTimeout(100)
      assert.equal(seenRequests.length, 0, "leave before /since finishes must not PUT /seen")

      // Leave while still hidden before /since finishes, then release /since -> still unread, so still 0 PUT /seen.
      releaseInitialSince()
      const banner = pane.locator("[data-attention-away]")
      await banner.waitFor()
      // Dispatch pagehide while unread away banner is visible -> still must not PUT /seen.
      await page.evaluate(() => {
        window.dispatchEvent(new Event("pagehide"))
      })
      await page.waitForTimeout(100)
      assert.equal(seenRequests.length, 0, "leave while away banner unread must not PUT /seen")

      await page.evaluate(() => window.__setDocVis("visible"))
      await banner.locator("[data-attention-away-dismiss]").click()
      await banner.waitFor({ state: "detached" })
      assert.equal(seenRequests.length, 1, "dismiss sends one PUT /seen")

      // Dismissed, now leave with paired visibilitychange(hidden) + pagehide -> deduped to 1 PUT with keepalive:true.
      await page.evaluate(() => {
        window.__setDocVis("hidden")
        window.dispatchEvent(new Event("pagehide"))
      })
      await page.waitForFunction(() => window.__seenFetchOpts.length >= 2)
      await page.waitForTimeout(100)
      assert.equal(seenRequests.length, 2, "hidden + pagehide within dedupe window must send only 1 leave PUT /seen")
      const fetchOpts = await page.evaluate(() => window.__seenFetchOpts)
      assert.equal(fetchOpts[1].keepalive, true, "leave PUT /seen must set keepalive: true")
      assert.equal(fetchOpts[1].hasSignal, false, "keepalive leave PUT /seen must omit aborting timeout signal")

      // Switch tab back -> re-fetches /since and re-shows banner.
      currentSince = {
        seen_at: NOW - 60 * 60_000,
        now: NOW,
        away_ms: 60 * 60_000,
        show: true,
        done_count: 4,
        new_todos_count: 1,
        inferred_todos_count: 0,
        new_decisions_count: 1,
      }
      await page.evaluate(() => window.__setDocVis("visible"))
      await banner.waitFor()
      assert.ok((await banner.innerText()).includes("4 件完成"), "visible return must refresh away summary")
    } finally {
      await awayCtx.context.close()
    }

    // Non-owner workspace must not probe /api/digest/bot or show unbound notice
    const memberCtx = await openChat({
      width: 1512,
      height: 982,
      workspaceRole: "member",
      shellOwner: false,
      digestBot: { schedule_id: null, digest_state: { state: "unbound" } },
      todosSeed: [],
    })
    try {
      const { page, digestBotRequests } = memberCtx
      await page.locator("[data-chat-todos]").waitFor()
      await page.waitForTimeout(100)
      assert.equal(digestBotRequests.length, 0, "non-owner must not call /api/digest/bot")
      assert.equal(await page.locator("[data-chat-todos-unbound]").count(), 0, "non-owner must not render unbound link")
    } finally {
      await memberCtx.context.close()
    }
  }

  // 10. #1206 P2 Steve goals: auto-expand on exception, exceptions-first sort, inline steps + wake-up log, right-rail Goal detail
  {
    const mkSteveGoal = (id, text, updated, summary, goalLog = []) => ({
      id,
      text,
      state: "open",
      item_id: null,
      matter: null,
      due: null,
      due_quote: null,
      due_kind: null,
      due_date: null,
      origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } },
      writer: "steve",
      created: NOW - 30 * 60_000,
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
      progress: {
        done: summary.done_steps,
        open: Math.max(0, summary.total_steps - summary.done_steps),
        dropped: 0,
        total: summary.total_steps,
        pct: summary.total_steps ? Math.round((summary.done_steps / summary.total_steps) * 100) : 0,
      },
      goal_summary: summary,
      goal_log: goalLog,
      sources: [],
      people: [],
    })

    const gNeeds = mkSteveGoal(
      "td_steve_needs",
      "推进 Q4 报销自动化上线",
      NOW - 2 * 60_000,
      {
        goal_id: "td_steve_needs",
        done_steps: 1,
        total_steps: 2,
        needs_owner_count: 1,
        stuck_count: 0,
        cancelled_count: 0,
        top_state: { state: "needs_owner" },
        preview_step: {
          id: "td_s_wait_dec",
          text: "确认生产审批流阈值",
          state: { state: "needs_owner" },
          item_id: "ST-205",
          item_title: "并发拉取对账流水",
          decision_id: "dec_1",
          waits: [{ wait: { kind: "decision", ref: "dec_1" }, since: NOW - 5 * 60_000 }],
          updated_at: NOW - 5 * 60_000,
          done_via: null,
        },
        steps: [
          {
            id: "td_s_done_item",
            text: "补齐报销单据校验规则",
            state: { state: "done" },
            item_id: "ST-201",
            item_title: "补齐报销校验",
            decision_id: null,
            waits: [],
            updated_at: NOW - 10 * 60_000,
            done_via: "rule:item",
          },
          {
            id: "td_s_wait_dec",
            text: "确认生产审批流阈值",
            state: { state: "needs_owner" },
            item_id: "ST-205",
            item_title: "并发拉取对账流水",
            decision_id: "dec_1",
            waits: [{ wait: { kind: "decision", ref: "dec_1" }, since: NOW - 5 * 60_000 }],
            updated_at: NOW - 5 * 60_000,
            done_via: null,
          },
        ],
      },
      [
        {
          id: "chg_goal_1",
          at: NOW - 4 * 60_000,
          target_id: "td_steve_needs",
          kind: "goal_tick",
          actor: "steve",
          summary: "事项 ST-201 完成，下一步等待决策 dec_1",
        },
      ],
    )

    const gStuck = mkSteveGoal(
      "td_steve_stuck",
      "同步供应商发票对账表",
      NOW - 8 * 60_000,
      {
        goal_id: "td_steve_stuck",
        done_steps: 0,
        total_steps: 1,
        needs_owner_count: 0,
        stuck_count: 1,
        cancelled_count: 0,
        top_state: { state: "stuck" },
        preview_step: {
          id: "td_s_stuck_1",
          text: "联系财务对账机器人导出报表",
          state: { state: "stuck" },
          item_id: null,
          item_title: null,
          decision_id: null,
          waits: [],
          updated_at: NOW - 8 * 60_000,
          done_via: null,
        },
        steps: [
          {
            id: "td_s_stuck_1",
            text: "联系财务对账机器人导出报表",
            state: { state: "stuck" },
            item_id: null,
            item_title: null,
            decision_id: null,
            waits: [],
            updated_at: NOW - 8 * 60_000,
            done_via: null,
          },
        ],
      },
      [],
    )

    const { context, page } = await openChat({
      lang: "zh-CN",
      width: 1512,
      height: 982,
      todosSeed: [...baseTodos, gNeeds, gStuck],
    })
    try {
      const pane = page.locator("[data-chat-todos]")
      await pane.locator('[data-chat-steve-goal="td_steve_needs"]').waitFor()
      const runningToggle = pane.locator('[data-chat-todos-group-toggle="running"]')
      assert.equal(await runningToggle.getAttribute("aria-expanded"), "true", "exception Steve goals must auto-expand Steve 在推进")
      assert.ok((await runningToggle.innerText()).includes("Steve 在推进"))

      // Exceptions-first: stuck goal appears above needs_owner goal inside Steve 在推进
      const goalOrder = await pane.locator('[data-chat-todos-group="running"] [data-chat-steve-goal]').evaluateAll((els) =>
        els.map((el) => el.getAttribute("data-chat-steve-goal")),
      )
      assert.deepEqual(goalOrder, ["td_steve_stuck", "td_steve_needs"])
      assert.ok((await pane.locator('[data-chat-steve-goal="td_steve_stuck"]').innerText()).includes("卡住"))
      assert.ok((await pane.locator('[data-chat-steve-goal="td_steve_needs"]').innerText()).includes("等你 1 项"))
      // Decision cards stay strictly in 待我决定, never inside running
      assert.equal(await pane.locator('[data-chat-todos-group="running"] [data-decision-card]').count(), 0)
      // Steve goals/steps never leak into 我的待办
      assert.equal(await pane.locator('[data-chat-todos-group="todo"] [data-chat-steve-goal]').count(), 0)

      // Expand inline steps & wake-up log via chevron without triggering row navigation
      await pane.locator('[data-chat-goal-toggle="td_steve_needs"]').click()
      const expandedBox = pane.locator('[data-chat-goal-expanded="td_steve_needs"]')
      await expandedBox.waitFor()
      const expandedText = await expandedBox.innerText()
      assert.ok(expandedText.includes("✓ 事项完成"), "done step must display ✓ 事项完成 annotation")
      assert.ok(expandedText.includes("事项 ST-201 完成"), "expanded goal must render wake-up log summary")

      // Click goal row to open Right-rail Goal Detail view
      await pane.locator('[data-chat-steve-goal="td_steve_needs"] a').click()
      const rightGoal = page.locator('[data-chat-right-goal="td_steve_needs"]')
      await rightGoal.waitFor()
      const rightTxt = await rightGoal.innerText()
      assert.ok(rightTxt.includes("推进 Q4 报销自动化上线"))
      assert.ok(rightTxt.includes("等你 1 项"))
      assert.ok(rightTxt.includes("1/2"))
      assert.ok(rightTxt.includes("✓ 事项完成"))
      assert.ok(rightTxt.includes("事项 ST-201 完成"))
      assert.equal(await rightGoal.locator('[data-chat-goal-step-decision="dec_1"]').count(), 1)
    } finally {
      await context.close()
    }
  }

  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["4-groups", "tags", "filter-menu-bounds", "urgent-fold", "reload-persist", "cap-5", "done-drawer", "quick-add", "1280-390-dark", "en", "sse-metadata-sync", "heartbeat-stable", "storage-ttl-fallback", "bottom-clear-focus", "p1-1205-states-away-1066", "p2-1206-steve-goals"] }))
} finally {
  for (const res of sseClients) res.destroy()
  sseServer.close()
  await browser.close()
}
