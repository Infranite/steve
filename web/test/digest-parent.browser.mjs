// Browser test for #1202: daily digest parent container item, cross-status batch sub-items folded by default,
// deterministic parent rollup & child summary cards, unwrapped Steve gateway actions, non-empty structured origin,
// and inferred todo badges + clickable source links + one-click remove with undo across views.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5215"
const errors = []

const NOW = new Date(2026, 11, 7, 15, 30, 0).getTime()
const redactedSecret = ["tok", "sample", "redacted", "01"].join("_")

const ws = { id: "ws_dg", name: "Fiction Lab", description: "", item_prefix: "ST", sort: 0, created: 0, role: "owner" }
const bots = [
  { id: "steve", name: "Steve", role: "Assistant", main: true, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_dg"] },
  { id: "bot_digest", name: "Digest Sorter", role: "Organizer", main: false, harness: "codex", model: "gpt-5", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_dg"] },
]

const baseItems = [
  { id: "ST-800", ws: "ws_dg", no: 800, title: "对话整理 · 12-07", state: { kind: "active" }, cycle: 1, revision: 2, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: null, bot_id: "bot_digest", source: "digest_parent", parent: null, created: NOW - 40 * 60_000, updated: NOW - 2 * 60_000, goals: 0, tags: [], deps: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false, sessionIds: [] },
  { id: "ST-801", ws: "ws_dg", no: 801, title: "对话整理 · 第 1 批", state: { kind: "closed", outcome: "finished", by: "steve" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: null, bot_id: "bot_digest", source: "digest_batch", parent: { item: "ST-800" }, created: NOW - 35 * 60_000, updated: NOW - 20 * 60_000, goals: 0, tags: [], deps: [], plan_done: 1, plan_total: 1, detail_stamp: 0, has_branch: false, sessionIds: [] },
  { id: "ST-802", ws: "ws_dg", no: 802, title: "对话整理 · 第 2 批", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: null, bot_id: "bot_digest", source: "digest_batch", parent: { item: "ST-800" }, created: NOW - 15 * 60_000, updated: NOW - 60_000, goals: 0, tags: [], deps: [], plan_done: 0, plan_total: 1, detail_stamp: 0, has_branch: false, sessionIds: ["sess_802"] },
  { id: "ST-803", ws: "ws_dg", no: 803, title: "检查网关最近动作", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: null, bot_id: "bot_digest", source: "sched", parent: null, created: NOW - 12 * 60_000, updated: NOW - 30_000, goals: 0, tags: [], deps: [], plan_done: 0, plan_total: 1, detail_stamp: 0, has_branch: false, sessionIds: ["sess_803"] },
]

const baseSessions = [
  { id: "sess_802", ws: "ws_dg", no: 1, item_id: "ST-802", bot_id: "bot_digest", harness: "codex", model: "gpt-5", cwd: "/tmp/wt", title: "对话整理 · 第 2 批", status: "running", created: NOW - 14 * 60_000, updated: NOW - 30_000, readonly: false, busy: true, queued: 0 },
  { id: "sess_803", ws: "ws_dg", no: 2, item_id: "ST-803", bot_id: "bot_digest", harness: "codex", model: "gpt-5", cwd: "/tmp/wt", title: "检查网关最近动作", status: "running", created: NOW - 12 * 60_000, updated: NOW - 20_000, readonly: false, busy: true, queued: 0 },
]

function makeFixture() {
  const todos = [
    { id: "td_need_1", text: "周五前回复林博发布窗口", state: "open", item_id: null, matter: null, due: null, due_quote: "周五 18:00 前确认", due_kind: null, due_date: "2026-12-11", origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } }, inferred_kind: "self_commitment", writer: "bot_digest", created: NOW - 20 * 60_000, updated: NOW - 20 * 60_000, closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 1, star: false, recur: null, progress: null, sources: [{ conv: "chan:dev-ops", message: "msg_1", name: "#dev-ops", href: "#/channels?conv=chan%3Adev-ops&msg=msg_1", excerpt: "林博：周五 18:00 前需要给测试反馈窗口" }], people: [] },
    { id: "td_need_2", text: "审批测试环境配额申请", state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: null, due_date: null, origin: { kind: "inferred", source: { kind: "flow_source", source: "digest" } }, inferred_kind: "approval_waiting", writer: "bot_digest", created: NOW - 10 * 60_000, updated: NOW - 10 * 60_000, closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 2, star: false, recur: null, progress: null, sources: [{ conv: "chan:eng-qa", message: "msg_2", name: "#eng-qa", href: "#/channels?conv=chan%3Aeng-qa&msg=msg_2", excerpt: "周宁：等待主人审批测试环境扩容配额" }], people: [] },
  ]
  const undoSnapshots = new Map()
  return { todos, undoSnapshots }
}

async function mountPage({ width = 1440, theme = "light", lang = "zh-CN" } = {}) {
  const fx = makeFixture()
  const page = await browser.newPage({ viewport: { width, height: 960 }, colorScheme: theme, reducedMotion: "reduce", locale: lang })
  page.setDefaultTimeout(12000)
  await page.clock.setFixedTime(NOW)
  page.on("pageerror", (e) => errors.push(`pageerror: ${e.message}`))
  page.on("response", (res) => {
    if (res.status() >= 400 && !res.url().includes("/api/people/me/avatar") && !res.url().includes("/api/stats/") && !res.url().includes("/@fs/")) {
      errors.push(`http ${res.status()}: ${res.url()}`)
    }
  })
  page.on("console", (msg) => {
    const txt = msg.text()
    if (msg.type() === "error" && !txt.includes("404 (Not Found)") && !txt.includes("403 (Forbidden)")) errors.push(`console.error: ${txt}`)
  })
  await page.addInitScript(({ theme, lang }) => {
    localStorage.setItem("steve-lang", lang)
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", theme)
    localStorage.setItem("steve-chat-rail", "open")
  }, { theme, lang })

  const currentNeeds = () => [
    {
      output_id: "ao_1",
      headline: "周五前回复林博发布窗口",
      ask_kind: "reply",
      inferred_kind: "self_commitment",
      todo_id: "td_need_1",
      todo_state: fx.todos.find((t) => t.id === "td_need_1")?.state ?? "open",
      source_label: "#dev-ops",
      source_href: "#/channels?conv=chan%3Adev-ops&msg=msg_1",
      due_quote: "周五 18:00 前确认",
      child_item_id: "ST-801",
    },
    {
      output_id: "ao_2",
      headline: "审批测试环境配额申请",
      ask_kind: "decide",
      inferred_kind: "approval_waiting",
      todo_id: "td_need_2",
      todo_state: fx.todos.find((t) => t.id === "td_need_2")?.state ?? "open",
      source_label: "#eng-qa",
      source_href: "#/channels?conv=chan%3Aeng-qa&msg=msg_2",
      due_quote: null,
      child_item_id: "ST-802",
    },
  ]

  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const path = new URL(req.url()).pathname
    const method = req.method()
    const body = req.postData() ? req.postDataJSON() : null
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})

    if (path === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
    if (path === "/api/shell") {
      return json({
        version: "0.4.12", web_version: "0.4.12", owner: true, update: null, workspace: ws, workspaces: [ws],
        bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: [ws.id] })),
        projects: [], tags: [], tagUses: {}, settings: { theme, onboard: "done" }, devices: [], runtimes: [], notifications: [], notifySeen: 0,
      })
    }
    if (path === "/api/snapshot") {
      return json({ epoch: "ep_dg", rev: 1, cursor: "1", views: { decision: [], item: baseItems, session: baseSessions, message: { views: [], next: null, rev: 1 } } })
    }
    if (path === "/api/views") return json({ rev: 1, views: [], missing: [] })
    if (path === "/api/stream") return
    if (path === "/api/me") return json({ user: { id: "u_linbo", name: "林博", email: "linbo@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
    if (path === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (path === "/api/plugins/themes") return json({ themes: [] })
    if (path === "/api/summary") return json({ ws: ws.id, workspace_name: ws.name, thinking: false, hold: null })
    if (path === "/api/notifications") return json([])
    if (path === "/api/conversations/channels") return json({ channels: [] })
    if (path === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (path === "/api/calendar/sources") return json([])
    if (path === "/api/calendar/events") return json({ range: { from: "2026-12-07", to: "2026-12-07", tz: "Asia/Shanghai", from_ms: NOW, to_ms: NOW + 86_400_000 }, events: [], calendars: [] })
    if (path === "/api/settings/models") {
      return json({ steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null }, harnesses: [], max: 3, purposes: [], agents: [] })
    }
    if (path === "/api/digest/todos" && method === "GET") return json({ todos: fx.todos })
    const todoStateMatch = /^\/api\/digest\/todos\/([^/]+)$/.exec(path)
    if (todoStateMatch && method === "POST") {
      const target = fx.todos.find((x) => x.id === todoStateMatch[1])
      if (!target) return json({ error: "not_found" }, 404)
      const changeId = "ch_state_" + target.id
      fx.undoSnapshots.set(changeId, { id: target.id, state: target.state })
      target.state = body.state
      return json({ ok: true, change: changeId, next: null })
    }
    const undoMatch = /^\/api\/digest\/changes\/([^/]+)\/undo$/.exec(path)
    if (undoMatch && method === "POST") {
      const prev = fx.undoSnapshots.get(undoMatch[1])
      if (prev) {
        const target = fx.todos.find((x) => x.id === prev.id)
        if (target) target.state = prev.state
      }
      return json({ ok: true })
    }
    if (path === "/api/items/ST-800") {
      return json({
        id: "ST-800",
        source: ["整理", "digest_parent"],
        cwd: null, branch: null, plan: [], goalsList: [], planRounds: [], timeline: [], artifacts: [], decisions: [], dependents: [], annotations: [],
        origin_view: { kind: "digest_parent", label: "定期整理", text: "计划「对话整理」：12-07 当日汇总（54 段对话）", href: "#/auto?flow=flw_digest" },
        digest_rollup: {
          parent_item_id: "ST-800",
          flow_id: "flw_digest",
          schedule_name: "对话整理",
          local_day: "2026-12-07",
          progress: { batch_count: 2, running_batches: 1, packets_done: 5, packets_waiting: 49, packets_failed: 0, total_segments: 54 },
          exposures: [
            { output_id: "exp_1", headline: `#dev-ops 出现疑似明文凭据（${redactedSecret}…）`, severity: "critical", source_label: "#dev-ops", source_href: "#/channels?conv=chan%3Adev-ops&msg=msg_sec", child_item_id: "ST-801" },
          ],
          needs_owner: currentNeeds(),
          recorded: { todos_count: 2, memories_count: 3, summaries_count: 2, segments_count: 5 },
          inputs: [
            { conv: "chan:dev-ops", name: "#dev-ops", packets: 30, href: "#/channels?conv=chan%3Adev-ops" },
            { conv: "chan:eng-qa", name: "#eng-qa", packets: 24, href: "#/channels?conv=chan%3Aeng-qa" },
          ],
          children: [
            { item_id: "ST-801", batch_no: 1, phase: "closed", outcome: "finished", packets_leased: 3, packets_done: 3, packets_failed: 0, todos_count: 1 },
            { item_id: "ST-802", batch_no: 2, phase: "active", outcome: null, packets_leased: 2, packets_done: 2, packets_failed: 0, todos_count: 1 },
          ],
          audit_changes: [
            { id: "chg_1", op: "todo_add", target: "td_need_1", child_item_id: "ST-801", packet_id: "pkt_1", created: NOW - 25 * 60_000 },
          ],
        },
        digest_batch: null,
        thread: { follow: false, origin_msg: null },
      })
    }
    if (path === "/api/items/ST-801") {
      return json({
        id: "ST-801",
        source: ["整理批次", "digest_batch"],
        parent: { item: "ST-800" },
        cwd: null, branch: null, plan: [], goalsList: [], planRounds: [], timeline: [], artifacts: [], decisions: [], dependents: [], annotations: [],
        origin_view: { kind: "digest_batch", label: "整理批次", text: "计划「对话整理」 · 第 1 批：54 段对话待整理", href: "#/auto?flow=flw_digest" },
        digest_rollup: null,
        digest_batch: {
          child_item_id: "ST-801",
          parent_item_id: "ST-800",
          parent_title: "对话整理 · 12-07",
          flow_id: "flw_digest",
          schedule_name: "对话整理",
          local_day: "2026-12-07",
          batch_no: 1,
          packets_leased: 3,
          packets_done: 3,
          packets_failed: 0,
          backlog_at_start: 54,
          todos_count: 1,
          changes_count: 4,
          inputs: [{ conv: "chan:dev-ops", name: "#dev-ops", packets: 3, href: "#/channels?conv=chan%3Adev-ops" }],
          needs_owner: [currentNeeds()[0]],
          exposures: [{ output_id: "exp_1", headline: `#dev-ops 出现疑似明文凭据（${redactedSecret}…）`, severity: "critical", source_label: "#dev-ops", source_href: "#/channels?conv=chan%3Adev-ops&msg=msg_sec", child_item_id: "ST-801" }],
          audit_changes: [{ id: "chg_1", op: "todo_add", target: "td_need_1", child_item_id: "ST-801", packet_id: "pkt_1", created: NOW - 25 * 60_000 }],
        },
        thread: { follow: false, origin_msg: null },
      })
    }
    if (path === "/api/items/ST-802") {
      return json({
        id: "ST-802",
        source: ["整理批次", "digest_batch"],
        parent: { item: "ST-800" },
        cwd: null, branch: null, plan: [], goalsList: [], planRounds: [], timeline: [], artifacts: [], decisions: [], dependents: [], annotations: [],
        origin_view: { kind: "digest_batch", label: "定期整理", text: "计划「对话整理」：54 段对话待整理", href: "#/auto?flow=flw_digest" },
        digest_rollup: null,
        digest_batch: {
          child_item_id: "ST-802",
          parent_item_id: "ST-800",
          parent_title: "对话整理 · 12-07",
          flow_id: "flw_digest",
          schedule_name: "对话整理",
          local_day: "2026-12-07",
          batch_no: 2,
          packets_leased: 2,
          packets_done: 2,
          packets_failed: 0,
          backlog_at_start: 51,
          todos_count: 1,
          changes_count: 2,
          inputs: [{ conv: "chan:eng-qa", name: "#eng-qa", packets: 2, href: "#/channels?conv=chan%3Aeng-qa" }],
          needs_owner: [currentNeeds()[1]],
          exposures: [],
          audit_changes: [],
        },
        thread: { follow: false, origin_msg: null },
      })
    }
    if (path === "/api/items/ST-803") {
      return json({
        id: "ST-803",
        source: ["schedule", "flow_run"],
        cwd: "/tmp/wt", branch: null, plan: [], goalsList: [], planRounds: [], timeline: [], artifacts: [], decisions: [], dependents: [], annotations: [],
        origin_view: { kind: "schedule", label: "定期整理", text: "计划「对话整理」：54 段对话待整理", href: "#/auto?flow=flw_digest" },
        digest_rollup: null,
        digest_batch: null,
        thread: { follow: false, origin_msg: null },
      })
    }
    if (path === "/api/sessions/sess_802/events" || path === "/api/sessions/sess_803/events") {
      return json({
        events: [
          { seq: 1, ts: NOW - 12 * 60_000, kind: "user", data: { text: "整理待处理对话", via: "me" } },
          { seq: 2, ts: NOW - 11 * 60_000, kind: "tool", data: { tool: { id: "t1", origin: "steve", name: "steve_tool_call", category: "read", target: "Steve", action: { type: "tool", args: { name: "mcp_steve_steve_digest_batch", arguments: { limit: 10 } } }, phase: "succeeded" } } },
          { seq: 3, ts: NOW - 10 * 60_000, kind: "tool", data: { tool: { id: "t2", origin: "steve", name: "steve_tool_call", category: "read", target: "Steve", action: { type: "tool", args: { name: "mcp_steve_steve_digest_read", arguments: { packet: "pkt_12", chunk: 1 } } }, phase: "running" } } },
        ],
        oldest: 1,
        newest: 3,
      })
    }
    if (path.startsWith("/api/stats/")) return json({ error: "not_found" }, 404)
    if (/^\/api\/items\/ST-80[0123]\/git$/.test(path)) {
      return json({ status: "none", branch: null, worktree: null, files: [] })
    }
    if (/^\/api\/items\/ST-80[0123]\/workflow$/.test(path)) {
      return json({ run: null })
    }
    return json({})
  })
  return { page, fx }
}

try {
  // 1. Items list folding + cross-status expansion + Rollup & Batch detail + Todo remove/undo
  const { page } = await mountPage({ width: 1440, theme: "light" })
  await page.goto(base + "/#/items")
  await page.locator('[data-item-row="ST-800"]').waitFor()
  assert.equal(await page.locator('[data-item-row="ST-801"]').count(), 0, "closed batch child must start folded under digest parent")
  assert.equal(await page.locator('[data-item-row="ST-802"]').count(), 0, "active batch child must start folded under digest parent")

  const toggle = page.locator('[data-item-children-toggle="ST-800"]')
  assert.equal(await toggle.getAttribute("data-children-collapsed"), "true")
  assert.match(await toggle.innerText(), /2/)
  await toggle.click()
  await page.locator('[data-item-row="ST-801"]').waitFor()
  await page.locator('[data-item-row="ST-802"]').waitFor()
  assert.equal(await page.locator('[data-item-row="ST-801"]').getAttribute("data-item-depth"), "1")
  assert.equal(await page.locator('[data-item-row="ST-802"]').getAttribute("data-item-depth"), "1")

  // 2. Parent item detail rollup
  await page.goto(base + "/#/items/ST-800")
  await page.locator('[data-digest-rollup="ST-800"]').waitFor()
  const exposures = page.locator('[data-digest-exposures]')
  await exposures.waitFor()
  const progress = page.locator('[data-digest-progress]')
  await progress.waitFor()
  // Security exposure appears visually above progress
  const expBox = await exposures.boundingBox()
  const progBox = await progress.boundingBox()
  assert.ok(expBox && progBox && expBox.y < progBox.y, "exposures must be pinned above progress")
  assert.match(await progress.innerText(), /5\s*\/\s*54/)
  assert.match(await page.locator('[data-digest-recorded]').innerText(), /待办 2/)
  assert.match(await page.locator('[data-digest-inputs]').innerText(), /#dev-ops/)
  assert.equal(await page.locator('[data-digest-audit]').getAttribute("open"), null, "audit details must stay collapsed by default")
  await page.locator('[data-digest-batch-row="ST-801"]').click()

  // 3. Batch child detail card
  await page.locator('[data-digest-batch="ST-801"]').waitFor()
  assert.match(await page.locator('[data-parent-item="ST-800"]').innerText(), /整理批次 · ST-800/)
  assert.match(await page.locator('[data-digest-batch-outputs]').innerText(), /待办 1/)
  await page.locator('[data-digest-back-parent]').click()
  await page.locator('[data-digest-rollup="ST-800"]').waitFor()

  // 4. One-click remove inferred todo on Rollup card + undo toast restores it
  await page.locator('[data-todo-remove="td_need_1"]').click()
  await page.waitForFunction(() => !document.querySelector('[data-todo-remove="td_need_1"]'))
  await page.getByRole("button", { name: "撤销" }).click()
  await page.locator('[data-todo-remove="td_need_1"]').waitFor()

  // 5. Chat view: folded children excluded from sidebar + right rail origin & unwrapped actions
  await page.goto(base + "/#/")
  await page.locator('[data-chat-todos]').waitFor()
  assert.equal(await page.locator('[data-chat-todos] [href="#/items/ST-801"]').count(), 0)
  assert.equal(await page.locator('[data-chat-todos] [href="#/items/ST-802"]').count(), 0)

  const idleToggle = page.locator('[data-chat-todos-group-toggle="idle"]')
  if ((await idleToggle.getAttribute("aria-expanded")) === "false") await idleToggle.click()
  await page.locator('[data-chat-todo-row="item:ST-800"] a').click()
  await page.locator('[data-chat-right-panel="overview"]').waitFor()
  const parentOriginSec = page.locator('[data-chat-right-section="origin"]')
  await parentOriginSec.waitFor()
  await page.waitForFunction(() => (document.querySelector('[data-chat-right-section="origin"]')?.textContent ?? "").includes("12-07 当日汇总"))
  assert.match(await parentOriginSec.innerText(), /计划「对话整理」：12-07 当日汇总/)
  assert.equal(await page.locator('[data-chat-right-origin-link]').getAttribute("href"), "#/auto?flow=flw_digest")

  const runningToggle = page.locator('[data-chat-todos-group-toggle="running"]')
  if ((await runningToggle.getAttribute("aria-expanded")) === "false") await runningToggle.click()
  await page.locator('[data-chat-todo-row="item:ST-803"] a').click()
  const originSec = page.locator('[data-chat-right-section="origin"]')
  await originSec.waitFor()
  await page.waitForFunction(() => (document.querySelector('[data-chat-right-section="origin"]')?.textContent ?? "").includes("54 段对话待整理"))
  assert.match(await originSec.innerText(), /计划「对话整理」：54 段对话待整理/)
  assert.equal(await page.locator('[data-chat-right-origin-link]').getAttribute("href"), "#/auto?flow=flw_digest")

  const actionsSec = page.locator('[data-chat-right-section="actions"]')
  await actionsSec.waitFor()
  await page.waitForFunction(() => (document.querySelector('[data-chat-right-section="actions"]')?.textContent ?? "").includes("pkt_12 #1"))
  const actionsText = await actionsSec.innerText()
  assert.ok(!actionsText.includes("Steve · Steve"), `right rail must never show "Steve · Steve", got: ${actionsText}`)
  assert.match(actionsText, /pkt_12 #1|limit 10/)

  // 6. Todos page shows inferred badges + clickable source link
  await page.goto(base + "/#/todos")
  await page.locator('[data-todo="td_need_1"]').waitFor()
  assert.match(await page.locator('[data-todo="td_need_1"] [data-todo-origin]').innerText(), /推断 · 你的承诺/)
  assert.equal(
    await page.locator('[data-todo="td_need_1"] [data-todo-source-link]').getAttribute("href"),
    "#/channels?conv=chan%3Adev-ops&msg=msg_1",
  )
  await page.locator('[data-todo="td_need_2"]').waitFor()
  assert.match(await page.locator('[data-todo="td_need_2"] [data-todo-origin]').innerText(), /推断 · 等你审批/)

  await page.close()
  assert.deepEqual(errors, [], `unexpected page errors: ${errors.join("; ")}`)
} catch (err) {
  if (errors.length > 0) console.error("Captured browser errors:", errors)
  throw err
} finally {
  await browser.close()
}
