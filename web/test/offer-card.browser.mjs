// Browser smoke for OFFER card placement preview, Node/tag selection, multi-offer decomposition, and zero-eligible fallback.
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
const dispatchNodes = {
  nodes: [
    { id: "local", name: "Hub 本机", local: true, online: true, tags: ["macos"], active_sessions: 1, max_sessions: 8, load_per_cpu: 0.2 },
    { id: "mac-mini", name: "Mac mini", local: false, online: true, tags: ["macos", "heavy"], active_sessions: 3, max_sessions: 8, load_per_cpu: 0.45 },
    { id: "mbp", name: "MacBook Pro", local: false, online: true, tags: ["macos", "fast"], active_sessions: 0, max_sessions: 8, load_per_cpu: 0.1 },
  ],
  tags: ["fast", "heavy", "macos"],
}
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前端与后端代码实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "bot_doc", name: "文档", role: "写和整理文档、调研笔记", main: false, harness: "antigravity", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#60a5fa" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "bot_off", name: "停用测试", role: "已停用 Bot", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#6c7a89" }, default_project: null, prompt: null, device: null, enabled: false, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]

function initialMessages() {
  return [
    messageView({ id: "u_1", ws: "default", author: "me", text: "页面按钮间距不太齐", created: now - 70_000 }),
    messageView({
      id: "m_offer_1",
      ws: "default",
      author: "steve",
      text: "需要调整前端样式。",
      created: now - 60_000,
      meta: {
        origin: "u_1",
        offers: [{
          id: "o1",
          title: "优化预览样式",
          goal: "统一按钮间距",
          project: null,
          tags: ["t_fe"],
          bot: "dev",
          node: null,
          node_tags: [],
          deps: [],
          reason: "steve_selected",
          why: "开发 Bot 负责前端样式调整且当前负载低",
          state: "open",
        }],
      },
    }),
    messageView({ id: "u_2", ws: "default", author: "me", text: "派发说明也要更新", created: now - 50_000 }),
    messageView({
      id: "m_offer_2",
      ws: "default",
      author: "steve",
      text: "可以补齐说明文档。",
      created: now - 40_000,
      meta: {
        origin: "u_2",
        offers: [{
          id: "o1",
          title: "补齐使用文档",
          goal: "整理派发规则说明",
          project: null,
          tags: [],
          bot: "dev",
          node: null,
          node_tags: [],
          deps: [],
          reason: "only_eligible",
          state: "open",
        }],
      },
    }),
    messageView({ id: "u_3", ws: "default", author: "me", text: "紧急修复一下", created: now - 30_000 }),
    messageView({
      id: "m_offer_3",
      ws: "default",
      author: "steve",
      text: "建议交给停用测试 Bot 处理。",
      created: now - 20_000,
      meta: {
        origin: "u_3",
        offers: [{
          id: "o1",
          title: "紧急热修复",
          goal: "Steve 选择了已停用的 Bot",
          project: null,
          tags: [],
          bot: "bot_off",
          node: null,
          node_tags: [],
          deps: [],
          why: "历史上修过同类问题",
          rejected: "bot",
          state: "open",
        }],
      },
    }),
    messageView({ id: "u_4", ws: "default", author: "me", text: "把节点均衡和前端一起拆开推进", created: now - 10_000 }),
    messageView({
      id: "m_offer_batch",
      ws: "default",
      author: "steve",
      text: "建议拆解为后端与前端两步并行推进。",
      created: now - 5_000,
      meta: {
        origin: "u_4",
        offers: [
          {
            id: "api",
            title: "后端接口",
            goal: "实现均衡调度接口",
            project: "prj_1",
            tags: [],
            bot: "dev",
            node: "mac-mini",
            node_tags: [],
            deps: [],
            reason: "steve_selected",
            state: "open",
          },
          {
            id: "ui",
            title: "前端页面",
            goal: "接入调度与拆解卡片",
            project: null,
            tags: [],
            bot: "dev",
            node: null,
            node_tags: ["macos", "fast"],
            deps: ["api"],
            reason: "steve_selected",
            state: "open",
          },
        ],
      },
    }),
    messageView({ id: "u_5", ws: "default", author: "me", text: "局部不用与警告渲染测试", created: now - 3_000 }),
    messageView({
      id: "m_offer_partial",
      ws: "default",
      author: "steve",
      text: "给你两步局部可控方案。",
      created: now - 1_000,
      meta: {
        origin: "u_5",
        offers: [
          {
            id: "prep",
            title: "准备环境",
            goal: "安装依赖",
            project: null,
            tags: [],
            bot: "dev",
            node: null,
            node_tags: [],
            deps: [],
            reason: "steve_selected",
            warnings: [{ kind: "duplicate_key", key: "k" }],
            state: "open",
          },
          {
            id: "run",
            title: "执行回归",
            goal: "跑全量回归",
            project: null,
            tags: [],
            bot: "dev",
            node: null,
            node_tags: ["macos"],
            deps: ["prep"],
            reason: "steve_selected",
            warnings: [{ kind: "cycle_broken", dep: "prep" }],
            state: "open",
          },
        ],
      },
    }),
  ]
}

const runtimes = [
  { id: "codex", name: "Codex", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
  { id: "antigravity", name: "Antigravity", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
  { id: "claude-code", name: "Claude Code", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
]

const errors = []
try {
  for (const width of [1280, 390]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 860 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })

    let messages = initialMessages()
    const items = []
    const offerCalls = []
    let failNextOverride = true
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
          projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [],
          runtimes,
        } })
      }
      if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/dispatch-nodes") return route.fulfill({ json: dispatchNodes })
      if (p === "/api/snapshot") {
        return route.fulfill({ json: snapshotViews({ item: items, session: [], decision: [], message: pageResponse(messages, rev, null) }, { rev, cursor: `fixture:${rev}` }) })
      }
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") return route.fulfill({ json: viewsResponse([], rev) })
      if (p === "/api/views/page") return route.fulfill({ json: pageResponse([], rev, null) })
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      if (p.startsWith("/api/stats/")) return route.fulfill({ status: 404, json: {} })
      const match = /^\/api\/thread\/([^/]+)\/offer$/.exec(p)
      if (match && method === "POST") {
        const msgId = decodeURIComponent(match[1])
        const body = route.request().postDataJSON()
        offerCalls.push({ id: msgId, body })
        if (msgId === "m_offer_2" && body.bot === "bot_doc" && failNextOverride) {
          failNextOverride = false
          return route.fulfill({
            status: 409,
            json: {
              error: "该 Bot 不在 Team 的启用成员中。",
              placement: { reason: "outside_team", rejected: [{ bot: "bot_doc", reason: "outside_team" }] },
            },
          })
        }
        rev += 1
        const batchReqs = Array.isArray(body.items) ? body.items : null
        const createdItems = []
        const frames = []
        let updatedMsg = null
        messages = messages.map((m) => {
          if (m.id !== msgId) return m
          const curOffers = Array.isArray(m.meta?.offers) ? m.meta.offers : []
          let nextOffers = curOffers
          if (!body.take) {
            nextOffers = curOffers.map((o) =>
              !body.offer_id || o.id === body.offer_id ? { ...o, state: "dismissed" } : o,
            )
          } else if (batchReqs) {
            const byId = new Map(batchReqs.map((r) => [r.offer_id, r]))
            nextOffers = curOffers.map((o) => {
              const req = byId.get(o.id)
              if (!req) return o
              const itemId = `ST-${100 + offerCalls.length * 10 + createdItems.length}`
              const botId = req.bot ?? o.bot ?? "dev"
              const iv = itemView({ id: itemId, title: o.title, bot_id: botId, state: { kind: "active" }, created: now, updated: now })
              items.push(iv)
              createdItems.push(iv)
              frames.push({ type: "item", op: "upsert", id: itemId, view: iv })
              return { ...o, state: "taken", item: itemId, bot: botId }
            })
          } else {
            const targetId = body.offer_id ?? curOffers.find((o) => o.state === "open")?.id
            nextOffers = curOffers.map((o) => {
              if (o.id !== targetId) return o
              const itemId = `ST-${100 + offerCalls.length * 10 + createdItems.length}`
              const botId = body.bot ?? o.bot ?? "dev"
              const iv = itemView({ id: itemId, title: o.title || `Offer ${msgId}`, bot_id: botId, state: { kind: "active" }, created: now, updated: now })
              items.push(iv)
              createdItems.push(iv)
              frames.push({ type: "item", op: "upsert", id: itemId, view: iv })
              return { ...o, state: "taken", item: itemId, bot: botId }
            })
          }
          updatedMsg = { ...m, meta: { ...m.meta, offers: nextOffers } }
          return updatedMsg
        })
        if (updatedMsg) {
          frames.push({ type: "message", op: "upsert", id: msgId, view: updatedMsg })
          publish(patchFrame(frames, rev))
        }
        return route.fulfill({
          json: {
            message_id: `reply_${msgId}`,
            item: createdItems[0] ? { id: createdItems[0].id } : undefined,
            items: createdItems.map((x) => ({ id: x.id })),
          },
        })
      }
      return route.fulfill({ status: 200, json: {} })
    })

    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
    })
    await page.goto(base + "/")

    // 1. Multi-offer decomposition (at the bottom where chat starts) renders batch cards, enforces dep ordering, and dispatches together.
    const batch = page.locator('[data-offer-batch="m_offer_batch"]')
    await batch.waitFor()
    assert.match(await batch.innerText(), /拆解为 2 张卡片/)
    assert.match(await page.locator('[data-offer-deps="ui"]').innerText(), /前置：后端接口/)
    assert.equal(await page.locator('[data-offer-take="api"]').isDisabled(), false)
    assert.equal(await page.locator('[data-offer-take="ui"]').isDisabled(), true, "dependent sibling cannot be taken individually while prereq is open")
    await page.locator('[data-offer-unbind-project="api"]').click()
    const nodeUi = page.locator('[data-offer-node="m_offer_batch:ui"]')
    await nodeUi.click()
    const nodeListbox = page.getByRole("listbox")
    await nodeListbox.waitFor()
    await nodeListbox.getByRole("option", { name: /Mac mini/ }).click()
    await nodeListbox.waitFor({ state: "detached" })
    const postBatch = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_batch/offer") && r.request().method() === "POST")
    await page.locator('[data-offer-batch="m_offer_batch"] [data-offer-take-all]').click()
    await postBatch
    await batch.waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 1)
    assert.deepEqual(offerCalls[0], {
      id: "m_offer_batch",
      body: {
        take: true,
        items: [
          { offer_id: "api", project: null },
          { offer_id: "ui", node: "mac-mini", node_tags: [] },
        ],
      },
    })

    // 1b. m_offer_partial renders OfferWarning badges, preserves #2 and titled dep when sibling #1 is dismissed individually.
    const partial = page.locator('[data-offer-batch="m_offer_partial"]')
    await partial.waitFor()
    await partial.locator('[data-offer-warning="duplicate_key"]').waitFor()
    await partial.locator('[data-offer-warning="cycle_broken"]').waitFor()
    assert.equal(await partial.locator('[data-offer-take="run"]').isDisabled(), true)
    const disPrep = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_partial/offer") && r.request().method() === "POST")
    await partial.locator('[data-offer-dismiss="prep"]').click()
    await disPrep
    await partial.waitFor({ state: "visible" })
    const runItem = partial.locator('[data-offer-item="run"]')
    await runItem.waitFor()
    assert.match(await runItem.innerText(), /#2/)
    assert.match(await runItem.locator('[data-offer-deps="run"]').innerText(), /准备环境（前置已不用）/)
    assert.equal(await runItem.locator('[data-offer-take="run"]').isDisabled(), false)
    const fastChip = runItem.locator('[data-node-tag-chip="fast"]')
    assert.equal(await fastChip.getAttribute("aria-pressed"), "false")
    await fastChip.click()
    assert.equal(await fastChip.getAttribute("aria-pressed"), "true")
    const takeRun = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_partial/offer") && r.request().method() === "POST")
    await runItem.locator('[data-offer-take="run"]').click()
    await takeRun
    await partial.waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 3)
    assert.deepEqual(offerCalls[1], { id: "m_offer_partial", body: { take: false, offer_id: "prep" } })
    assert.deepEqual(offerCalls[2], { id: "m_offer_partial", body: { take: true, offer_id: "run", node_tags: ["macos", "fast"] } })

    await page.locator('[data-chat-scroll]').evaluate((el) => {
      el.dispatchEvent(new WheelEvent("wheel", { deltaY: -400 }))
      el.scrollTop = 0
      el.dispatchEvent(new Event("scroll"))
    })

    // 2. Steve's chosen Bot and rationale show on m_offer_1; Node picker lists auto/nodes; taking without override sends { take: true, offer_id: "o1" }.
    const bot1 = page.locator('[data-offer-bot="m_offer_1"]')
    await bot1.waitFor()
    assert.match(await bot1.innerText(), /Steve 推荐 · 开发 Bot/)
    assert.match(await page.locator('[data-offer-why="m_offer_1"]').innerText(), /开发 Bot 负责前端样式调整且当前负载低/)
    const node1 = page.locator('[data-offer-node="m_offer_1"]')
    await node1.waitFor()
    assert.match(await node1.innerText(), /由 Steve 自动选节点/)
    await bot1.click()
    const listbox1 = page.getByRole("listbox")
    await listbox1.waitFor()
    assert.match(await listbox1.innerText(), /Steve 选择了这个 Bot/)
    assert.equal(await listbox1.getByRole("option", { name: /停用测试/ }).count(), 0, "disabled bots must not be selectable")
    await page.keyboard.press("Escape")
    await listbox1.waitFor({ state: "detached" })
    const post1 = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_1/offer") && r.request().method() === "POST")
    await page.locator('[data-offer="m_offer_1"] [data-offer-take]').click()
    await post1
    await page.locator('[data-offer="m_offer_1"]').waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 4)
    assert.deepEqual(offerCalls[3], { id: "m_offer_1", body: { take: true, offer_id: "o1" } })

    // 3. Switching Bot on m_offer_2 sends explicit bot override; a 409 placement refusal keeps the offer open for retry.
    const bot2 = page.locator('[data-offer-bot="m_offer_2"]')
    await bot2.waitFor()
    assert.match(await bot2.innerText(), /唯一合格 · 开发 Bot/)
    await bot2.click()
    const listbox2 = page.getByRole("listbox")
    await listbox2.waitFor()
    assert.match(await listbox2.innerText(), /当前唯一合格的 Bot/)
    await listbox2.getByRole("option", { name: /文档 Bot/ }).click()
    await listbox2.waitFor({ state: "detached" })
    assert.match(await bot2.innerText(), /文档 Bot/)
    const post2Blocked = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_2/offer") && r.request().method() === "POST")
    await page.locator('[data-offer="m_offer_2"] [data-offer-take]').click()
    assert.equal((await post2Blocked).status(), 409)
    await page.locator('[data-offer="m_offer_2"]').waitFor({ state: "visible" })
    const post2 = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_2/offer") && r.request().method() === "POST")
    await page.locator('[data-offer="m_offer_2"] [data-offer-take]').click()
    assert.equal((await post2).status(), 200)
    await page.locator('[data-offer="m_offer_2"]').waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 6)
    assert.deepEqual(offerCalls[4], { id: "m_offer_2", body: { take: true, offer_id: "o1", bot: "bot_doc" } })
    assert.deepEqual(offerCalls[5], { id: "m_offer_2", body: { take: true, offer_id: "o1", bot: "bot_doc" } })

    // 4. Rejected Steve choice surfaces the real rejection reason, blocks take until owner switches Bot.
    const bot3 = page.locator('[data-offer-bot="m_offer_3"]')
    await bot3.waitFor()
    assert.match(await bot3.innerText(), /停用测试 Bot（不可用）/)
    assert.match(await page.locator('[data-offer="m_offer_3"] [data-offer-rejected="bot"]').innerText(), /Bot 已停用或不再属于当前工作空间/)
    assert.equal(await page.locator('[data-offer="m_offer_3"] [data-offer-take]').isDisabled(), true)
    await bot3.click()
    const listbox3 = page.getByRole("listbox")
    await listbox3.waitFor()
    assert.match(await listbox3.innerText(), /请在此改选其他执行 Bot/)
    await listbox3.getByRole("option", { name: /Steve · 协调者/ }).click()
    await listbox3.waitFor({ state: "detached" })
    const post3 = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_3/offer") && r.request().method() === "POST")
    await page.locator('[data-offer="m_offer_3"] [data-offer-take]').click()
    await post3
    await page.locator('[data-offer="m_offer_3"]').waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 7)
    assert.deepEqual(offerCalls[6], { id: "m_offer_3", body: { take: true, offer_id: "o1", bot: "steve" } })

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `no horizontal overflow at ${width}px`)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["offer preview reason", "disabled bots excluded", "default auto take", "switch target bot override", "unassigned preview fallback", "multi-offer batch & node/project override", "1280/390px"] }))
} finally {
  for (const c of sseClients) c.destroy()
  sse.close()
  await browser.close()
}
