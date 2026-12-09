// PR 1 browser smoke test: `@` item picker (including archived items), affectUI `<Select>` ref roles,
// localized message ref capsules, OfferRelations, SupplementSummaries, and CycleReopen/CancelledRoute cards.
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
const LONG_ITEM_TITLE = `长标题前缀-${"甲".repeat(250)}`
const EXPECTED_CLIPPED_TITLE = Array.from(LONG_ITEM_TITLE).slice(0, 200).join("")

const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前后端实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev2", name: "开发二", role: "备选研发", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#38bdf8" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]
const runtimes = [
  { id: "codex", name: "Codex", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
  { id: "claude-code", name: "Claude Code", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
]

function buildState() {
  const items = [
    itemView({ id: "ST-240", title: "已归档旧事项", bot_id: "dev", state: { kind: "closed", outcome: "completed" }, archived: true, cycle: 1, revision: 1, created: now - 95_000, updated: now - 30_000 }),
    itemView({ id: "ST-251", title: "已关闭事项", bot_id: "dev", state: { kind: "active" }, cycle: 2, revision: 2, created: now - 90_000, updated: now - 10_000 }),
    itemView({ id: "ST-260", title: "已取消事项甲", bot_id: "dev", state: { kind: "closed", outcome: "cancelled" }, cycle: 1, revision: 1, created: now - 85_000, updated: now - 20_000 }),
    itemView({ id: "ST-261", title: "已取消事项乙", bot_id: "dev", state: { kind: "closed", outcome: "cancelled" }, cycle: 1, revision: 1, created: now - 84_000, updated: now - 19_000 }),
    itemView({ id: "ST-270", title: "提议池设计", bot_id: "dev", state: { kind: "active" }, created: now - 60_000, updated: now - 10_000 }),
    itemView({ id: "ST-282", title: "会话隔离设计", bot_id: "dev", state: { kind: "active" }, created: now - 55_000, updated: now - 10_000 }),
    itemView({ id: "ST-299", title: LONG_ITEM_TITLE, bot_id: "dev", state: { kind: "active" }, created: now - 50_000, updated: now - 10_000 }),
  ]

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
        steps: {
          route: {
            kind: "supplement",
            modelKind: "supplement",
            confidence: 1.0,
            signals: ["structured"],
            guard: "structured",
            refItems: ["ST-251"],
            ms: 5,
          },
          tools: [],
        },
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
        cancelled_routes: [
          {
            item_id: "ST-260",
            item_title: "已取消事项甲",
            origin_message_id: "u_cancel_1",
            summary: "补充给 ST-260 的重启需求",
            truncated: false,
            state: "open",
          },
          {
            item_id: "ST-261",
            item_title: "已取消事项乙",
            origin_message_id: "u_cancel_1",
            summary: "为 ST-261 新建事项",
            truncated: false,
            state: "open",
          },
        ],
      },
    }),
    messageView({ id: "u_offer", ws: "default", author: "me", text: "拆两件事做", created: now - 15_000 }),
    messageView({
      id: "m_offer",
      ws: "default",
      author: "steve",
      text: "检测到 2 项独立任务：",
      created: now - 14_000,
      meta: {
        origin: "u_offer",
        offers: [{
          id: "ui",
          title: "补前端提示",
          goal: "补前端提示",
          bot: "dev",
          deps: ["ST-270"],
          relations: [{ item_id: "ST-270", kind: "blocks", source: "model" }],
          tags: [],
          node_tags: [],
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

  return { items, messages }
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
        await new Promise((r) => setTimeout(r, 80))
        const q = (u.searchParams.get("q") ?? "").toLowerCase()
        const matchedBots = [{ id: "dev", name: "开发" }].filter((b) => !q || b.id.includes(q) || b.name.toLowerCase().includes(q))
        return route.fulfill({ json: { bots: matchedBots, parties: [] } })
      }
      if (p === "/api/snapshot") {
        return route.fulfill({
          json: snapshotViews({
            item: state.items.filter((i) => !i.archived),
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
          const iv = state.items.find((x) => x.id === id)
          return iv ? [{ type: "item", id, view: iv }] : []
        })
        return route.fulfill({ json: viewsResponse(views, rev) })
      }
      if (p === "/api/views/page") {
        if (u.searchParams.get("kind") === "item" && u.searchParams.get("status") === "archived") {
          return route.fulfill({ json: pageResponse(state.items.filter((i) => i.archived), rev, null) })
        }
        return route.fulfill({ json: pageResponse([], rev, null) })
      }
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

      const routeActionMatch = p.match(/^\/api\/thread\/([^/]+)\/route-action$/)
      if (routeActionMatch && method === "POST") {
        const msgId = routeActionMatch[1]
        const body = route.request().postDataJSON()
        routeActions.push({ msgId, ...body })
        rev += 1
        const msg = state.messages.find((m) => m.id === msgId)
        if (body.action === "undo_reopen") {
          const entry = msg.meta.cycle_reopens.find((c) => c.item_id === body.item_id)
          entry.state = "undone"
          publish(patchFrame([{ type: "message", op: "upsert", id: msg.id, view: msg }], rev))
          return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true, item_id: body.item_id, state: "undone" } })
        }
        if (body.action === "reopen") {
          const entry = msg.meta.cancelled_routes.find((r) => r.item_id === body.item_id)
          entry.state = "reopened"
          entry.result_item_id = body.item_id
          publish(patchFrame([{ type: "message", op: "upsert", id: msg.id, view: msg }], rev))
          return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true, item_id: body.item_id, state: "reopened", result_item_id: body.item_id } })
        }
        if (body.action === "create_new") {
          const newItem = itemView({ id: "ST-290", title: "为 ST-261 新建事项", bot_id: "dev", state: { kind: "active" }, created: now, updated: now })
          state.items.push(newItem)
          const entry = msg.meta.cancelled_routes.find((r) => r.item_id === body.item_id)
          entry.state = "created_new"
          entry.result_item_id = "ST-290"
          publish(patchFrame([
            { type: "item", op: "upsert", id: "ST-290", view: newItem },
            { type: "message", op: "upsert", id: msg.id, view: msg },
          ], rev))
          return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true, item_id: body.item_id, state: "created_new", result_item_id: "ST-290" } })
        }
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
    await page.locator('[data-supplement-summary="ST-270"]').waitFor()
    await page.waitForTimeout(50)

    // 0. Async `@` menu shrink while highlighted beyond new tail must clamp on Enter (no TypeError).
    const ta = page.locator("[data-composer='chat'] textarea")
    await ta.click()
    await ta.type("@开发")
    await page.locator("[data-ref-menu='@']").waitFor()
    await page.waitForFunction(() => document.querySelectorAll("[data-ref-menu='@'] [data-ref-opt]").length === 2)
    await ta.press("ArrowDown")
    await page.waitForFunction(() => document.querySelectorAll("[data-ref-menu='@'] [data-ref-opt]").length === 1)
    await ta.press("Enter")
    assert.equal(await ta.inputValue(), "@开发 ")
    await ta.fill("")

    // 1. `@` item picker includes archived items (Must-Fix #7), clips titles to <= 200 chars, uses affectUI Select for role, sends `refs`, renders localized badge
    await ta.click()
    await ta.type("@ST-24")
    await page.locator("[data-ref-menu='@']").waitFor()
    await page.locator('[data-ref-opt="item:ST-240"]').click()
    await page.locator('[data-composer-ref="ST-240"]').waitFor()
    assert.equal(await ta.inputValue(), "")

    await ta.click()
    await ta.type("@ST-27")
    await page.locator("[data-ref-menu='@']").waitFor()
    await page.locator('[data-ref-opt="item:ST-270"]').click()
    await page.locator('[data-composer-ref="ST-270"]').waitFor()

    // Role selector is an affectUI <Select> trigger button (not native <select>)
    const roleBtn = page.locator('[data-ref-relation="ST-270"]')
    assert.equal(await roleBtn.evaluate((el) => el.tagName), "BUTTON")
    await roleBtn.click()
    await page.getByRole("option", { name: "相关" }).click()

    await ta.click()
    await ta.type("@ST-29")
    await page.locator("[data-ref-menu='@']").waitFor()
    await page.locator('[data-ref-opt="item:ST-299"]').click()
    await page.locator('[data-composer-ref="ST-299"]').waitFor()

    await ta.click()
    await ta.type("@ST-28")
    await page.locator('[data-ref-opt="item:ST-282"]').click()
    await page.locator('[data-composer-ref="ST-282"]').waitFor()
    await page.locator('[data-ref-remove="ST-282"]').click()
    assert.equal(await page.locator('[data-composer-ref="ST-282"]').count(), 0)

    await ta.fill("补充给提议池的完整设计")
    await ta.press("Enter")
    await page.locator('[data-msg-ref="ST-270"]').waitFor()
    const badgeText = await page.locator('[data-msg-ref="ST-270"]').textContent()
    assert.ok(badgeText?.includes("相关事项"), `expected localized relation label, got: ${badgeText}`)
    assert.ok(!badgeText?.includes("(relates)"), `raw enum must not render: ${badgeText}`)
    assert.equal(sentPayloads.length, 1)
    assert.deepEqual(sentPayloads[0].refs, [
      { kind: "item", id: "ST-240", title: "已归档旧事项" },
      { kind: "item", id: "ST-270", title: "提议池设计", relation: "relates" },
      { kind: "item", id: "ST-299", title: EXPECTED_CLIPPED_TITLE },
    ])
    assert.equal(Array.from(sentPayloads[0].refs[2].title).length, 200)

    // 2. Render OfferRelations, CycleReopenCards (interactive Undo), CancelledRouteCards (interactive Reopen/CreateNew), and SupplementSummaries
    // Sending the new message auto-scrolls the virtualized thread to the bottom; scan top-to-bottom so cards mount reliably regardless of font/column width.
    const waitVirtualized = async (selector) => {
      await page.locator('[data-chat-scroll]').evaluate((el) => {
        el.dispatchEvent(new WheelEvent("wheel", { deltaY: -800 }))
        el.scrollTop = 0
        el.dispatchEvent(new Event("scroll"))
      })
      await page.waitForFunction((sel) => {
        if (document.querySelector(sel)) return true
        const el = document.querySelector("[data-chat-scroll]")
        if (!el) return false
        const maxTop = Math.max(0, el.scrollHeight - el.clientHeight)
        if (el.scrollTop < maxTop) {
          el.scrollTop = Math.min(maxTop, el.scrollTop + Math.max(200, Math.floor(el.clientHeight * 0.7)))
          el.dispatchEvent(new Event("scroll"))
        }
        return Boolean(document.querySelector(sel))
      }, selector)
      await page.locator(selector).waitFor()
    }
    await waitVirtualized('[data-cycle-reopen="ST-251"] [data-cycle-reopen-timeline="ST-251"]')
    await page.locator('[data-cycle-reopen-undo="ST-251"]').click()
    await page.locator('[data-cycle-reopen="ST-251"][data-cycle-reopen-state="undone"]').waitFor()

    await waitVirtualized('[data-cancelled-reopen="ST-260"]')
    await page.locator('[data-cancelled-reopen="ST-260"]').click()
    await page.locator('[data-cancelled-route="ST-260"][data-cancelled-route-state="reopened"]').waitFor()

    await waitVirtualized('[data-cancelled-create="ST-261"]')
    await page.locator('[data-cancelled-create="ST-261"]').click()
    await page.locator('[data-cancelled-route="ST-261"][data-cancelled-route-state="created_new"]').waitFor()
    assert.deepEqual(routeActions, [
      { msgId: "m_reopen", item_id: "ST-251", action: "undo_reopen" },
      { msgId: "m_cancel_1", item_id: "ST-260", action: "reopen" },
      { msgId: "m_cancel_1", item_id: "ST-261", action: "create_new" },
    ])

    await waitVirtualized('[data-offer-relations]')
    await waitVirtualized('[data-supplement-summary="ST-270"] [data-supplement-timeline="ST-270"]')

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, test: "thread-routing-refs", viewports: [1280, 390] }))
} finally {
  sse.close()
  await browser.close()
}
