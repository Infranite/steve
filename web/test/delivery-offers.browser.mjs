// Browser smoke for delivery flow-back follow-up offers: mutually exclusive plan groups,
// independent multi-issue batches, empty merged-PR deliveries, and permanent dismissal.
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
import { createServer } from "node:http"
import { itemView, messageView, pageResponse, patchFrame, snapshotViews, viewsResponse } from "./fixtures/wire-views.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"
const shots = process.env.STEVE_TEST_SHOTS || ""
if (shots) mkdirSync(shots, { recursive: true })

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
  nodes: [{ id: "local", name: "Hub 本机", local: true, online: true, tags: ["macos"], active_sessions: 0, max_sessions: 8, load_per_cpu: 0.1 }],
  tags: ["macos"],
}
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前端与后端代码实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]
const runtimes = [
  { id: "codex", name: "Codex", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
  { id: "claude-code", name: "Claude Code", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
]

function initialState() {
  const closedState = { kind: "closed", outcome: "finished", by: "acceptance" }
  const items = [
    itemView({ id: "ST-10", title: "修复登录报错并合入 PR #401", bot_id: "dev", state: closedState, delivery_revision: 1, created: now - 90_000, updated: now - 80_000 }),
    itemView({ id: "ST-11", title: "评审支付重试改动", bot_id: "dev", state: closedState, delivery_revision: 1, created: now - 70_000, updated: now - 60_000 }),
    itemView({ id: "ST-12", title: "调研离线队列持久化方案", bot_id: "dev", state: closedState, delivery_revision: 1, created: now - 50_000, updated: now - 40_000 }),
    itemView({ id: "ST-13", title: "分析调度器重构收益", bot_id: "dev", state: closedState, delivery_revision: 1, created: now - 30_000, updated: now - 20_000 }),
  ]
  const messages = [
    messageView({ id: "u_code", ws: "default", author: "me", text: "把登录空指针修完并合 PR", created: now - 90_000 }),
    messageView({
      id: "m_code",
      ws: "default",
      author: "steve",
      text: "已完成修复并合入 PR #401，相关单测与边界检查全部通过。",
      item_id: "ST-10",
      created: now - 80_000,
      meta: {
        origin: "u_code",
        delivery_offer_key: "ST-10:1:1",
        card: {
          item: "ST-10",
          state: "done",
          at: now - 80_000,
          offer_delivery_key: "ST-10:1:1",
          delivery: { text: "已完成修复并合入 PR #401，相关单测与边界检查全部通过。", full: true, at: now - 80_000 },
        },
      },
    }),
    messageView({ id: "u_rev", ws: "default", author: "me", text: "帮我评审一下支付重试改动", created: now - 70_000 }),
    messageView({
      id: "m_rev",
      ws: "default",
      author: "steve",
      text: "评审完成，发现 3 处可修问题，均互不阻塞。",
      item_id: "ST-11",
      created: now - 60_000,
      meta: {
        origin: "u_rev",
        delivery_offer_key: "ST-11:1:1",
        card: {
          item: "ST-11",
          state: "done",
          at: now - 60_000,
          offer_delivery_key: "ST-11:1:1",
          delivery: { text: "评审完成，发现 3 处可修问题，均互不阻塞。", full: true, at: now - 60_000 },
        },
        offers: [
          { id: "i1", title: "补全幂等键校验", goal: "校验重复请求幂等键", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "steve_selected", state: "open" },
          { id: "i2", title: "超时释放分布式锁", goal: "避免异常路径锁泄漏", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "steve_selected", state: "open" },
          { id: "i3", title: "透传支付错误码", goal: "保留下游网关原始错误码", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "steve_selected", state: "open" },
        ],
      },
    }),
    messageView({ id: "u_dismiss", ws: "default", author: "me", text: "看一下调度器重构报告", created: now - 50_000 }),
    messageView({
      id: "m_dismiss",
      ws: "default",
      author: "steve",
      text: "报告建议将定时器从轮询改为事件驱动。",
      item_id: "ST-13",
      created: now - 40_000,
      meta: {
        origin: "u_dismiss",
        delivery_offer_key: "ST-13:1:1",
        card: {
          item: "ST-13",
          state: "done",
          at: now - 40_000,
          offer_delivery_key: "ST-13:1:1",
          delivery: { text: "报告建议将定时器从轮询改为事件驱动。", full: true, at: now - 40_000 },
        },
        offers: [
          { id: "d1", title: "重构定时器调度", goal: "按报告改造成事件驱动调度器", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "steve_selected", state: "open" },
        ],
      },
    }),
    messageView({ id: "u_rep", ws: "default", author: "me", text: "给出离线队列持久化方案的取舍建议", created: now - 30_000 }),
    messageView({
      id: "m_rep",
      ws: "default",
      author: "steve",
      text: "报告已对比方案 A（SQLite WAL）与方案 B（独立写前日志），推荐方案 A。",
      item_id: "ST-12",
      created: now - 20_000,
      meta: {
        origin: "u_rep",
        delivery_offer_key: "ST-12:1:1",
        card: {
          item: "ST-12",
          state: "done",
          at: now - 20_000,
          offer_delivery_key: "ST-12:1:1",
          delivery: { text: "报告已对比方案 A（SQLite WAL）与方案 B（独立写前日志），推荐方案 A。", full: true, at: now - 20_000 },
        },
        offers: [
          {
            id: "A",
            title: "采用方案 A",
            goal: "基于 SQLite WAL 实现离线队列持久化",
            project: null,
            tags: [],
            bot: "dev",
            node: null,
            node_tags: [],
            deps: [],
            group: "plan",
            recommended: true,
            rationale: "改动小且直接复用现有存储，推荐作为默认方案落地。",
            reason: "steve_selected",
            state: "open",
          },
          {
            id: "B",
            title: "采用方案 B",
            goal: "构建独立写前日志持久化离线队列",
            project: null,
            tags: [],
            bot: "dev",
            node: null,
            node_tags: [],
            deps: [],
            group: "plan",
            recommended: false,
            rationale: "高并发吞吐更好，但需要额外维护日志文件与压缩。",
            reason: "steve_selected",
            state: "open",
          },
        ],
      },
    }),
  ]
  return { items, messages }
}

const errors = []
try {
  for (const [width, scheme] of [[1280, "light"], [1280, "dark"], [390, "light"]]) {
    const page = await browser.newPage({ locale: "zh-CN", colorScheme: scheme, viewport: { width, height: 900 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })

    let { items, messages } = initialState()
    const offerCalls = []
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
      if (p === "/api/dispatch-nodes") return route.fulfill({ json: dispatchNodes })
      if (p === "/api/snapshot") {
        return route.fulfill({ json: snapshotViews({ item: items, session: [], decision: [], message: pageResponse(messages, rev, null) }, { rev, cursor: `fixture:${rev}` }) })
      }
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") {
        const kind = u.searchParams.get("kind")
        const idsParam = u.searchParams.get("ids")
        const wanted = idsParam ? new Set(idsParam.split(",")) : null
        const list = kind === "item" ? (wanted ? items.filter((x) => wanted.has(x.id)) : items) : []
        return route.fulfill({ json: viewsResponse(list, rev) })
      }
      if (/^\/api\/items\/([^/]+)$/.test(p) && method === "GET") {
        const itemId = decodeURIComponent(p.split("/").pop())
        return route.fulfill({ json: { id: itemId, plan: [], goalsList: [], timeline: [], artifacts: [], decisions: [], dependents: [], annotations: [] } })
      }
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
        rev += 1
        const batchReqs = Array.isArray(body.items) ? body.items : null
        const createdItems = []
        const frames = []
        let updatedMsg = null
        let originId = msgId
        messages = messages.map((m) => {
          if (m.id !== msgId) return m
          originId = m.meta?.origin || msgId
          const curOffers = Array.isArray(m.meta?.offers) ? m.meta.offers : []
          let nextOffers = curOffers
          if (!body.take) {
            const targetIds = batchReqs ? new Set(batchReqs.map((r) => r.offer_id)) : null
            nextOffers = curOffers.map((o) =>
              (!body.offer_id && !targetIds) || o.id === body.offer_id || targetIds?.has(o.id)
                ? { ...o, state: "dismissed" }
                : o,
            )
          } else if (batchReqs) {
            const byId = new Map(batchReqs.map((r) => [r.offer_id, r]))
            nextOffers = curOffers.map((o) => {
              const req = byId.get(o.id)
              if (!req) return o
              const itemId = `ST-${200 + offerCalls.length * 10 + createdItems.length}`
              const botId = req.bot ?? o.bot ?? "dev"
              const iv = itemView({ id: itemId, title: o.title, bot_id: botId, state: { kind: "active" }, created: now, updated: now })
              items.push(iv)
              createdItems.push(iv)
              frames.push({ type: "item", op: "upsert", id: itemId, view: iv })
              return { ...o, state: "taken", item: itemId, bot: botId }
            })
          } else {
            const targetId = body.offer_id ?? curOffers.find((o) => o.state === "open")?.id
            const picked = curOffers.find((o) => o.id === targetId)
            const pickedGroup = picked?.group || null
            nextOffers = curOffers.map((o) => {
              if (o.id === targetId) {
                const itemId = `ST-${200 + offerCalls.length * 10 + createdItems.length}`
                const botId = body.bot ?? o.bot ?? "dev"
                const iv = itemView({ id: itemId, title: o.title, bot_id: botId, state: { kind: "active" }, created: now, updated: now })
                items.push(iv)
                createdItems.push(iv)
                frames.push({ type: "item", op: "upsert", id: itemId, view: iv })
                return { ...o, state: "taken", item: itemId, bot: botId }
              }
              if (pickedGroup && o.group === pickedGroup && o.state === "open") {
                return { ...o, state: "dismissed" }
              }
              return o
            })
          }
          updatedMsg = { ...m, meta: { ...m.meta, offers: nextOffers } }
          return updatedMsg
        })
        if (updatedMsg) {
          frames.push({ type: "message", op: "upsert", id: msgId, view: updatedMsg })
        }
        const appended = []
        if (body.take && createdItems.length === 1) {
          const only = createdItems[0]
          appended.push(messageView({
            id: `card_${msgId}_${only.id}`,
            ws: "default",
            author: "steve",
            text: `好，做成事项 ${only.id} 交给开发 Bot 了，对话内容作为上下文带入。`,
            item_id: only.id,
            created: now + rev,
            meta: { origin: originId, reply_to: msgId, card: { item: only.id, state: "run" } },
          }))
        } else if (body.take && createdItems.length > 1) {
          appended.push(messageView({
            id: `sum_${msgId}_${rev}`,
            ws: "default",
            author: "steve",
            text: `已拆解并派发 ${createdItems.length} 项任务：${createdItems.map((x) => `${x.id}（开发 Bot）`).join("、")}。`,
            created: now + rev,
            meta: { origin: originId, reply_to: msgId, batch_items: createdItems.map((x) => x.id) },
          }))
          for (const ci of createdItems) {
            appended.push(messageView({
              id: `card_${msgId}_${ci.id}`,
              ws: "default",
              author: "steve",
              text: ci.id,
              item_id: ci.id,
              created: now + rev,
              meta: { origin: originId, card_only: true, card: { item: ci.id, state: "run" } },
            }))
          }
        }
        messages.push(...appended)
        for (const am of appended) {
          frames.push({ type: "message", op: "upsert", id: am.id, view: am })
        }
        if (frames.length) publish(patchFrame(frames, rev))
        return route.fulfill({
          json: {
            message_id: appended[0]?.id ?? `reply_${msgId}`,
            item: createdItems[0] ? { id: createdItems[0].id } : undefined,
            items: createdItems.map((x) => ({ id: x.id })),
          },
        })
      }
      return route.fulfill({ status: 200, json: {} })
    })

    await page.addInitScript((s) => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
      localStorage.setItem("steve-theme", s)
    }, scheme)
    await page.goto(base + "/")

    // 1. Exclusive group on delivery report (`m_rep`).
    const groupCard = page.locator('[data-offer="m_rep"] [data-offer-group="plan"]')
    await groupCard.waitFor()
    assert.match(await groupCard.innerText(), /选一个方案开工/)
    assert.equal(await groupCard.locator('[data-offer-take-all]').count(), 0, "exclusive group must not show TakeAll")
    assert.equal(await groupCard.locator('[data-offer-option="A"]').getAttribute("aria-checked"), "true")
    assert.equal(await groupCard.locator('[data-offer-option="B"]').getAttribute("aria-checked"), "false")
    assert.match(await groupCard.locator('[data-offer-recommended="A"]').innerText(), /推荐/)
    assert.match(await groupCard.locator('[data-offer-rationale="A"]').innerText(), /改动小/)
    assert.match(await groupCard.locator('[data-offer-rationale="B"]').innerText(), /高并发/)
    assert.match(await groupCard.locator('[data-offer-take="A"]').innerText(), /开工：采用方案 A/)

    // Disengage auto-bottom follow before inspecting cards above.
    await page.locator('[data-chat-scroll]').evaluate((el) => {
      el.dispatchEvent(new WheelEvent("wheel", { deltaY: -400 }))
    })

    // 2. Single delivery offer (`m_dismiss`) & 3 independent review issues (`m_rev`) & merged-PR pure code (`m_code`).
    const revBatch = page.locator('[data-offer-batch="m_rev"]')
    await revBatch.waitFor()
    assert.match(await revBatch.innerText(), /有 3 项可接着做，要做成事项吗？/)
    assert.equal(await revBatch.locator('[data-offer-item]').count(), 3)
    assert.equal(await revBatch.locator('[data-offer-take-all]').count(), 1)

    const singleDismiss = page.locator('[data-offer="m_dismiss"]')
    await singleDismiss.waitFor()
    assert.match(await singleDismiss.innerText(), /要不要直接实现？/)

    await page.locator('[data-chat-scroll]').evaluate((el) => { el.scrollTop = 0 })
    await page.locator('[data-item-card="ST-10"]').waitFor()
    assert.equal(await page.locator('[data-offer="m_code"]').count(), 0, "merged PR pure code delivery must have no offer card")
    await page.locator('[data-chat-scroll]').evaluate((el) => { el.scrollTop = el.scrollHeight })
    await groupCard.waitFor()

    if (shots) {
      await page.locator('[data-chat-scroll]').evaluate((el) => { el.scrollTop = 0 })
      await page.locator('[data-item-card="ST-10"]').waitFor()
      if (width === 1280 && scheme === "light") {
        await page.locator('[data-item-card="ST-10"]').scrollIntoViewIfNeeded()
        await page.screenshot({ path: `${shots}/delivery-offers-merged-pr-1280-light.png`, animations: "disabled" })
      }
      await page.locator('[data-chat-scroll]').evaluate((el) => { el.scrollTop = el.scrollHeight })
      await groupCard.waitFor()
      await groupCard.scrollIntoViewIfNeeded()
      await page.screenshot({ path: `${shots}/delivery-offers-${width}-${scheme}.png`, animations: "disabled" })
      if (width === 1280 && scheme === "light") {
        await revBatch.scrollIntoViewIfNeeded()
        await page.screenshot({ path: `${shots}/delivery-offers-independent-1280-light.png`, animations: "disabled" })
      }
    }

    // Only run interactive mutations on the primary 1280 light pass.
    if (width === 1280 && scheme === "light") {
      // Switch to Plan B and start it.
      await groupCard.scrollIntoViewIfNeeded()
      await groupCard.locator('[data-offer-option="B"]').click()
      assert.equal(await groupCard.locator('[data-offer-option="A"]').getAttribute("aria-checked"), "false")
      assert.equal(await groupCard.locator('[data-offer-option="B"]').getAttribute("aria-checked"), "true")
      assert.match(await groupCard.locator('[data-offer-take="B"]').innerText(), /开工：采用方案 B/)

      const takeB = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_rep/offer") && r.request().method() === "POST")
      await groupCard.locator('[data-offer-take="B"]').click()
      assert.equal((await takeB).status(), 200)
      await page.locator('[data-offer="m_rep"]').waitFor({ state: "detached" })
      await page.locator('[data-item-card="ST-12"]').waitFor({ state: "visible" })
      assert.deepEqual(offerCalls[0], { id: "m_rep", body: { take: true, offer_id: "B" } })

      // Dismiss single delivery offer ("不用") -> stays dismissed across reload.
      await page.locator('[data-offer="m_dismiss"]').scrollIntoViewIfNeeded()
      const dismissReq = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_dismiss/offer") && r.request().method() === "POST")
      await page.locator('[data-offer="m_dismiss"] [data-offer-dismiss]').click()
      assert.equal((await dismissReq).status(), 200)
      await page.locator('[data-offer="m_dismiss"]').waitFor({ state: "detached" })
      assert.deepEqual(offerCalls[1], { id: "m_dismiss", body: { take: false, offer_id: "d1" } })

      // Dispatch all 3 independent review issues.
      await page.locator('[data-offer-batch="m_rev"]').scrollIntoViewIfNeeded()
      const takeAllReq = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_rev/offer") && r.request().method() === "POST")
      await page.locator('[data-offer-batch="m_rev"] [data-offer-take-all]').click()
      assert.equal((await takeAllReq).status(), 200)
      await page.locator('[data-offer="m_rev"]').waitFor({ state: "detached" })
      assert.equal(offerCalls[2].id, "m_rev")
      assert.equal(offerCalls[2].body.items.length, 3)

      // Reload and verify dismissed + taken cards remain gone.
      await page.reload()
      await page.locator('[data-item-card="ST-12"]').waitFor()
      assert.equal(await page.locator('[data-offer="m_rep"]').count(), 0)
      assert.equal(await page.locator('[data-offer="m_dismiss"]').count(), 0)
      assert.equal(await page.locator('[data-offer="m_rev"]').count(), 0)
      // Wait for saved reading-position restore (`requestAnimationFrame(show)` -> `preserveAnchor`)
      // to mount `[data-jump-bar]`, then cancel both `preserving` and bottom-follow (`stuck`) via
      // an upward wheel event before jumping to top (matches the pre-reload wheel at line 366).
      const hasSavedAnchor = await page.evaluate(() => {
        try {
          const raw = localStorage.getItem("steve:read:v1:default")
          return raw ? JSON.parse(raw)?.bottom === false : false
        } catch {
          return false
        }
      })
      if (hasSavedAnchor) await page.locator('[data-jump-bar]').waitFor()
      await page.locator('[data-chat-scroll]').evaluate((el) => {
        el.dispatchEvent(new WheelEvent("wheel", { deltaY: -400 }))
        el.scrollTop = 0
      })
      await page.locator('[data-item-card="ST-10"]').waitFor()
      assert.equal(await page.locator('[data-offer="m_code"]').count(), 0)

      if (shots) {
        await page.locator('[data-chat-scroll]').evaluate((el) => { el.scrollTop = el.scrollHeight })
        await page.locator('[data-item-card="ST-210"]').waitFor()
        await page.locator('[data-chat-scroll]').evaluate((el) => { el.scrollTop = el.scrollHeight })
        await page.screenshot({ path: `${shots}/delivery-offers-after-actions-1280-light.png`, animations: "disabled" })
      }
    }

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `no horizontal overflow at ${width}px`)
    await page.close()
  }

  assert.deepEqual(errors, [])
  console.log(JSON.stringify({
    passed: true,
    scenarios: ["exclusive group plan pick", "3 independent review issues", "merged PR no offer", "dismiss stays dismissed", "1280/390px"],
  }))
} finally {
  for (const c of sseClients) c.destroy()
  sse.close()
  await browser.close()
}
