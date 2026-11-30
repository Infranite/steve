// Browser smoke for ST-283: `@` item picker & structured refs, cycle_reopen undo, cancelled_route actions,
// supplement_summaries cards, and 4-section DepsWorkbenchPane inline mutation & empty-state contracts.
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { pageResponse, patchFrame, snapshotViews, viewsResponse, messageView, itemView } from "./fixtures/wire-views.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"

const sseClients = new Set()
let sseHead = 1
const publish = (o) => {
  const n = ++sseHead
  const chunk = `id: fixture:${n}\ndata: ${JSON.stringify(o)}\n\n`
  for (const c of sseClients) c.write(chunk)
}
const sse = createServer((req, res) => {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" })
  res.write(": ok\n\n")
  sseClients.add(res)
  req.on("close", () => sseClients.delete(res))
})
await new Promise((r) => sse.listen(0, "127.0.0.1", r))
const ssePort = sse.address().port

const now = Date.now()
const ws = { id: "default", name: "默认", description: "", item_prefix: "ST", sort: 0, created: 0 }
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前后端实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]
const runtimes = [
  { id: "codex", name: "Codex", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
  { id: "claude-code", name: "Claude Code", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
]

function buildState() {
  const items = new Map([
    ["ST-251", itemView({ id: "ST-251", title: "已关闭事项", bot_id: "dev", state: { kind: "active" }, cycle: 2, revision: 2, relations_count: 1, created: now - 90_000, updated: now - 10_000 })],
    ["ST-260", itemView({ id: "ST-260", title: "已取消事项甲", bot_id: "dev", state: { kind: "closed", outcome: "cancelled" }, cycle: 1, revision: 1, created: now - 85_000, updated: now - 20_000 })],
    ["ST-261", itemView({ id: "ST-261", title: "已取消事项乙", bot_id: "dev", state: { kind: "closed", outcome: "cancelled" }, cycle: 1, revision: 1, created: now - 80_000, updated: now - 20_000 })],
    ["ST-268", itemView({ id: "ST-268", title: "关联事项 A", bot_id: "dev", state: { kind: "active" }, created: now - 70_000, updated: now - 15_000 })],
    ["ST-269", itemView({ id: "ST-269", title: "关联事项 B", bot_id: "dev", state: { kind: "active" }, created: now - 65_000, updated: now - 15_000 })],
    ["ST-270", itemView({ id: "ST-270", title: "提议池设计", bot_id: "dev", state: { kind: "waiting", blockers: ["dep"] }, deps: ["ST-260"], relations_count: 4, created: now - 60_000, updated: now - 10_000 })],
    ["ST-282", itemView({ id: "ST-282", title: "会话隔离设计", bot_id: "dev", state: { kind: "active" }, created: now - 55_000, updated: now - 10_000 })],
    ["ST-290", itemView({ id: "ST-290", title: "依赖 ST-270 的下游", bot_id: "dev", state: { kind: "active" }, deps: ["ST-270"], relations_count: 1, created: now - 50_000, updated: now - 10_000 })],
    ["ST-299", itemView({ id: "ST-299", title: "无关联空白事项", bot_id: "dev", state: { kind: "active" }, created: now - 40_000, updated: now - 10_000 })],
  ])

  const details = new Map([
    ["ST-251", {
      dependents: [],
      relations: [{ item_id: "ST-251", kind: "from", reason: "补充第 1 轮后开启第 2 轮", source: "structured", created: now - 5_000, prev_cycle: 1, new_cycle: 2 }],
    }],
    ["ST-260", { dependents: ["ST-270"], relations: [] }],
    ["ST-261", { dependents: [], relations: [] }],
    ["ST-268", { dependents: [], relations: [{ item_id: "ST-270", kind: "relates", reason: "同批评审", source: "structured", created: now - 40_000 }] }],
    ["ST-269", { dependents: [], relations: [{ item_id: "ST-270", kind: "relates", reason: "同批测试", source: "structured", created: now - 40_000 }] }],
    ["ST-270", {
      dependents: ["ST-290"],
      relations: [
        { item_id: "ST-260", kind: "blocks", reason: "需要先取消确认", source: "structured", created: now - 40_000 },
        { item_id: "ST-268", kind: "relates", reason: "同批评审", source: "structured", created: now - 40_000 },
        { item_id: "ST-269", kind: "relates", reason: "同批测试", source: "structured", created: now - 40_000 },
        { item_id: "ST-251", kind: "from", reason: "沿用上次方案", source: "structured", created: now - 35_000 },
      ],
    }],
    ["ST-282", { dependents: [], relations: [] }],
    ["ST-290", { dependents: [], relations: [{ item_id: "ST-270", kind: "blocks", source: "manual", created: now - 30_000 }] }],
    ["ST-299", { dependents: [], relations: [] }],
  ])

  const messages = [
    messageView({ id: "u_reopen", ws: "default", author: "me", text: "补充给 ST-251 的边界条件", created: now - 30_000 }),
    messageView({
      id: "m_reopen",
      ws: "default",
      author: "steve",
      text: "已为 ST-251 开新一轮。",
      created: now - 29_000,
      meta: {
        origin: "u_reopen",
        cycle_reopens: [{
          item_id: "ST-251",
          item_title: "已关闭事项",
          prev_cycle: 1,
          new_cycle: 2,
          prev_outcome: "completed",
          prev_delivery_revision: 1,
          prev_archived: true,
          summary: "补充给 ST-251 的边界条件摘要",
          truncated: true,
          state: "active",
        }],
      },
    }),
    messageView({ id: "u_cancel_1", ws: "default", author: "me", text: "补充给已取消事项 ST-260", created: now - 25_000 }),
    messageView({
      id: "m_cancel_1",
      ws: "default",
      author: "steve",
      text: "ST-260 已取消。",
      created: now - 24_000,
      meta: {
        origin: "u_cancel_1",
        cancelled_routes: [{
          item_id: "ST-260",
          item_title: "已取消事项甲",
          origin_message_id: "u_cancel_1",
          summary: "补充给 ST-260 的重启需求",
          truncated: false,
          state: "open",
        }],
      },
    }),
    messageView({ id: "u_cancel_2", ws: "default", author: "me", text: "补充给已取消事项 ST-261", created: now - 20_000 }),
    messageView({
      id: "m_cancel_2",
      ws: "default",
      author: "steve",
      text: "ST-261 已取消。",
      created: now - 19_000,
      meta: {
        origin: "u_cancel_2",
        cancelled_routes: [{
          item_id: "ST-261",
          item_title: "已取消事项乙",
          origin_message_id: "u_cancel_2",
          summary: "基于 ST-261 重做方案",
          truncated: false,
          state: "open",
        }],
      },
    }),
    messageView({ id: "u_long", ws: "default", author: "me", text: "长设计稿原文……", created: now - 10_000 }),
    messageView({
      id: "m_long",
      ws: "default",
      author: "steve",
      text: "已将完整设计稿送达 ST-270。",
      created: now - 9_000,
      meta: {
        origin: "u_long",
        supplement_summaries: [{
          item_id: "ST-270",
          item_title: "提议池设计",
          summary: "长设计稿前 160 字摘要内容",
          truncated: true,
        }],
      },
    }),
  ]

  return { items, details, messages }
}

const errors = []
try {
  for (const width of [1280, 390]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 860 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })

    const state = buildState()
    const sentPayloads = []
    const routeActions = []
    const relationCalls = []
    let rev = 1
    sseHead = rev

    await page.route("**/*", async (route) => {
      const u = new URL(route.request().url())
      if (u.origin !== base) return route.abort()
      if (u.pathname === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "fixture", api: 2, login: { token: false, oidc: false } } })
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const method = route.request().method(), p = u.pathname
      if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })
      if (p === "/api/shell") {
        return route.fulfill({ json: {
          modules: { feishuRegistration: false },
          version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws],
          bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })),
          projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes,
        } })
      }
      if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/mention-options") {
        // Delay slightly to prove `@` item suggestions appear immediately without blocking on people RPC.
        await new Promise((r) => setTimeout(r, 80))
        const q = (u.searchParams.get("q") ?? "").toLowerCase()
        const matchedBots = [{ id: "dev", name: "开发" }].filter((b) => !q || b.id.includes(q) || b.name.toLowerCase().includes(q))
        return route.fulfill({ json: { bots: matchedBots, parties: [] } })
      }
      if (p === "/api/snapshot") {
        return route.fulfill({
          json: snapshotViews({
            item: [...state.items.values()],
            session: [],
            decision: [],
            message: pageResponse(state.messages, rev, null),
          }, { rev, cursor: `fixture:${rev}` }),
        })
      }
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") {
        const ids = (u.searchParams.get("ids") ?? "").split(",").filter(Boolean)
        const views = ids.flatMap((id) => {
          const iv = state.items.get(id)
          return iv ? [{ type: "item", id, view: iv }] : []
        })
        return route.fulfill({ json: viewsResponse(views, rev) })
      }
      if (p === "/api/views/page") return route.fulfill({ json: pageResponse([], rev, null) })
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      if (p.startsWith("/api/stats/")) return route.fulfill({ status: 404, json: {} })

      if (p === "/api/thread" && method === "POST") {
        const body = route.request().postDataJSON()
        sentPayloads.push(body)
        rev += 1
        const newMsg = messageView({
          id: `u_sent_${sentPayloads.length}`,
          ws: "default",
          author: "me",
          text: body.text,
          created: now + sentPayloads.length,
          meta: body.refs?.length ? { refs: body.refs } : null,
        })
        state.messages.push(newMsg)
        publish(patchFrame([{ type: "message", op: "upsert", id: newMsg.id, view: newMsg }], rev))
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { id: newMsg.id } })
      }

      const ra = /^\/api\/thread\/([^/]+)\/route-action$/.exec(p)
      if (ra && method === "POST") {
        const msgId = decodeURIComponent(ra[1])
        const body = route.request().postDataJSON()
        routeActions.push({ msgId, body })
        rev += 1
        let resultItemId
        const msg = state.messages.find((m) => m.id === msgId)
        if (body.action === "undo_reopen" && msg?.meta?.cycle_reopens) {
          msg.meta.cycle_reopens = msg.meta.cycle_reopens.map((c) =>
            c.item_id === body.item_id ? { ...c, state: "undone" } : c,
          )
        } else if ((body.action === "reopen" || body.action === "create_new") && msg?.meta?.cancelled_routes) {
          if (body.action === "create_new") {
            resultItemId = "ST-301"
            const newIv = itemView({ id: resultItemId, title: "基于取消事项新建", bot_id: "dev", state: { kind: "active" }, relations_count: 1, created: now, updated: now })
            state.items.set(resultItemId, newIv)
            state.details.set(resultItemId, { dependents: [], relations: [{ item_id: body.item_id, kind: "from", source: "structured", created: now }] })
            publish(patchFrame([{ type: "item", op: "upsert", id: resultItemId, view: newIv }], rev))
          } else {
            resultItemId = body.item_id
          }
          msg.meta.cancelled_routes = msg.meta.cancelled_routes.map((r) =>
            r.item_id === body.item_id
              ? { ...r, state: body.action === "reopen" ? "reopened" : "created_new", result_item_id: resultItemId }
              : r,
          )
        }
        publish(patchFrame([{ type: "message", op: "upsert", id: msgId, view: msg }], rev))
        return route.fulfill({
          status: 200,
          headers: { "x-steve-rev": String(rev) },
          json: { ok: true, item_id: body.item_id, result_item_id: resultItemId },
        })
      }

      const itemDet = /^\/api\/items\/([^/]+)$/.exec(p)
      if (itemDet && method === "GET") {
        const id = decodeURIComponent(itemDet[1])
        const iv = state.items.get(id)
        const det = state.details.get(id)
        if (!iv || !det) return route.fulfill({ status: 404, json: { error: "not found" } })
        return route.fulfill({
          json: {
            id,
            source: ["thread", "chat"],
            cwd: null,
            branch: null,
            plan: [],
            goalsList: [{ version: 1, text: iv.title, created: iv.created }],
            timeline: [],
            artifacts: [],
            decisions: [],
            dependents: det.dependents,
            relations: det.relations,
          },
        })
      }
      if (/^\/api\/items\/[^/]+\/(workflow|git)$/.test(p)) return route.fulfill({ json: { status: "empty", run: null } })

      const relAdd = /^\/api\/items\/([^/]+)\/relations$/.exec(p)
      if (relAdd && method === "POST") {
        const id = decodeURIComponent(relAdd[1])
        const body = route.request().postDataJSON()
        relationCalls.push({ op: "add", id, body })
        rev += 1
        const det = state.details.get(id)
        det.relations.push({ item_id: body.target, kind: body.kind, reason: body.reason, source: "manual", created: now })
        if (body.kind === "blocks") {
          const iv = state.items.get(id)
          iv.deps = [...new Set([...(iv.deps ?? []), body.target])]
          iv.detail_stamp = (iv.detail_stamp ?? 0) + 1
          publish(patchFrame([{ type: "item", op: "upsert", id, view: iv }], rev))
        } else {
          const iv = state.items.get(id)
          iv.detail_stamp = (iv.detail_stamp ?? 0) + 1
          iv.relations_count = det.relations.length
          publish(patchFrame([{ type: "item", op: "upsert", id, view: iv }], rev))
        }
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true } })
      }

      const relMut = /^\/api\/items\/([^/]+)\/relations\/([^/]+)$/.exec(p)
      if (relMut && (method === "PATCH" || method === "DELETE")) {
        const id = decodeURIComponent(relMut[1])
        const target = decodeURIComponent(relMut[2])
        const det = state.details.get(id)
        const iv = state.items.get(id)
        rev += 1
        if (method === "PATCH") {
          const body = route.request().postDataJSON()
          relationCalls.push({ op: "retype", id, target, body })
          det.relations = det.relations.filter((r) => !(r.item_id === target && r.kind === body.from_kind))
          det.relations.push({ item_id: target, kind: body.to_kind, reason: body.reason, source: "manual", created: now })
          if (body.from_kind === "blocks") iv.deps = (iv.deps ?? []).filter((d) => d !== target)
          if (body.to_kind === "blocks") iv.deps = [...new Set([...(iv.deps ?? []), target])]
        } else {
          const kind = u.searchParams.get("kind")
          const direction = u.searchParams.get("direction") ?? "outgoing"
          relationCalls.push({ op: "remove", id, target, kind, direction })
          if (direction === "incoming") {
            det.dependents = det.dependents.filter((d) => d !== target)
          } else {
            det.relations = det.relations.filter((r) => !(r.item_id === target && r.kind === kind))
            if (kind === "blocks") iv.deps = (iv.deps ?? []).filter((d) => d !== target)
          }
        }
        iv.detail_stamp = (iv.detail_stamp ?? 0) + 1
        iv.relations_count = det.relations.length
        publish(patchFrame([{ type: "item", op: "upsert", id, view: iv }], rev))
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true } })
      }

      return route.fulfill({ json: {} })
    })

    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
    })
    const shellDone = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/shell")
    await page.goto(base + "/#/chat")
    await shellDone
    await page.waitForSelector("[data-chat-page]")
    await page.locator('[data-cycle-reopen="ST-251"]').waitFor()
    await page.waitForTimeout(50)

    const openDepsTab = async (itemId) => {
      const detailDone = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/items/" + itemId)
      await page.goto(base + "/#/items/" + itemId)
      await detailDone
      if (width < 1024) {
        await page.locator('[data-mobile-item-tabs] [data-seg="deps"]').click()
      } else {
        await page.locator('[data-workbench-tab="deps"], [data-workbench-launch="deps"], [data-workbench-toggle]').first().waitFor()
        if (await page.locator('[data-workbench-tab="deps"]').count() > 0) {
          await page.locator('[data-workbench-tab="deps"]').click()
        } else if (await page.locator('[data-workbench-launch="deps"]').count() > 0) {
          await page.locator('[data-workbench-launch="deps"]').click()
        } else {
          await page.locator('[data-workbench-toggle]').click()
          await page.locator('[data-workbench-tab="deps"]').click()
        }
      }
      await page.locator("[data-workbench-deps]").waitFor()
    }

    // 1. `@` item picker -> capsules -> send structured `refs` -> user bubble renders capsule
    const ta = page.locator("[data-composer='chat'] textarea")
    await ta.click()
    await ta.type("@ST-27")
    await page.locator("[data-ref-menu='@']").waitFor()
    await page.locator('[data-ref-opt="item:ST-270"]').click()
    await page.locator('[data-composer-ref="ST-270"]').waitFor()
    assert.equal(await ta.inputValue(), "")

    await page.locator('[data-ref-relation="ST-270"]').selectOption("relates")
    await ta.click()
    await ta.type("@ST-28")
    await page.locator('[data-ref-opt="item:ST-282"]').click()
    await page.locator('[data-composer-ref="ST-282"]').waitFor()
    await page.locator('[data-ref-remove="ST-282"]').click()
    assert.equal(await page.locator('[data-composer-ref="ST-282"]').count(), 0)

    await ta.fill("补充给提议池的完整设计")
    await ta.press("Enter")
    await page.locator('[data-msg-ref="ST-270"]').waitFor()
    assert.equal(sentPayloads.length, 1)
    assert.deepEqual(sentPayloads[0].refs, [{ kind: "item", id: "ST-270", title: "提议池设计", relation: "relates" }])

    // 2. Cycle reopen card + Undo
    const reopenCard = page.locator('[data-cycle-reopen="ST-251"]')
    await reopenCard.waitFor()
    assert.equal(await reopenCard.getAttribute("data-cycle-reopen-state"), "active")
    await reopenCard.locator('[data-cycle-reopen-timeline="ST-251"]').waitFor()
    await reopenCard.locator('[data-cycle-reopen-undo="ST-251"]').click()
    await page.locator('[data-cycle-reopen="ST-251"][data-cycle-reopen-state="undone"]').waitFor()
    assert.deepEqual(routeActions[0], { msgId: "m_reopen", body: { item_id: "ST-251", action: "undo_reopen" } })

    // 3. Cancelled route prompt cards -> reopen & create_new
    await page.locator('[data-cancelled-reopen="ST-260"]').click()
    await page.locator('[data-cancelled-route="ST-260"][data-cancelled-route-state="reopened"]').waitFor()
    await page.locator('[data-cancelled-create="ST-261"]').click()
    await page.locator('[data-cancelled-route="ST-261"][data-cancelled-route-state="created_new"]').waitFor()
    await page.locator('[data-cancelled-route="ST-261"]').getByText("ST-301").waitFor()

    // 4. Long supplement summary card
    await page.locator('[data-supplement-summary="ST-270"] [data-supplement-timeline="ST-270"]').waitFor()

    // 5. Partitioned 4-section DepsWorkbenchPane on ST-270
    await openDepsTab("ST-270")
    const depsPane = page.locator("[data-workbench-deps]")
    for (const sec of ["blocks", "dependents", "relates", "from"]) {
      await depsPane.locator(`[data-deps-section="${sec}"]`).waitFor()
    }
    assert.equal(await depsPane.getByText("当前事项没有任何关联关系").count(), 0)

    // Inline add relates (ST-282)
    await depsPane.locator("[data-add-relates]").click()
    await page.locator('[data-relates-opt="ST-282"]').click()
    await depsPane.locator('[data-relation-row="relates:ST-282"]').waitFor()

    // Inline retype via affectUI Select (ST-268: relates -> blocks)
    await depsPane.locator('[data-relation-retype="relates:ST-268"]').click()
    await page.getByRole("option", { name: "前置依赖" }).click()
    await depsPane.locator('[data-relation-row="blocks:ST-268"]').waitFor()

    // Inline delete (ST-269)
    await depsPane.locator('[data-relation-remove="relates:ST-269"]').click()
    await depsPane.locator('[data-relation-row="relates:ST-269"]').waitFor({ state: "detached" })
    assert.ok(relationCalls.some((c) => c.op === "retype" && c.target === "ST-268" && c.body.to_kind === "blocks"))
    assert.ok(relationCalls.some((c) => c.op === "remove" && c.target === "ST-269" && c.kind === "relates"))

    // 6. Self cycle-reopen link on ST-251: non-empty pane, no retype/remove controls
    await openDepsTab("ST-251")
    await page.locator("[data-workbench-deps] [data-cycle-reopen-link]").waitFor()
    assert.equal(await page.locator('[data-relation-retype="from:ST-251"]').count(), 0)
    assert.equal(await page.locator("[data-workbench-deps]").getByText("当前事项没有任何关联关系").count(), 0)

    // 7. Truly empty item ST-299 shows empty state only when all 4 sections are empty
    await openDepsTab("ST-299")
    await page.locator("[data-workbench-deps]").getByText("当前事项没有任何关联关系").waitFor()

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, test: "thread-routing-refs", viewports: [1280, 390] }))
} finally {
  sse.close()
  await browser.close()
}
