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
    messageView({ id: "u_0", ws: "default", author: "me", text: "之前折叠的多卡片建议", created: now - 85_000 }),
    messageView({
      id: "m_offer_old_batch",
      ws: "default",
      author: "steve",
      text: "之前拆解了两项建议（已折叠）。",
      created: now - 80_000,
      meta: {
        origin: "u_0",
        offers: [
          { id: "f1", title: "历史步骤一", goal: "G1", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "steve_selected", state: "open", folded: true },
          { id: "f2", title: "历史步骤二", goal: "G2", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: ["f1"], reason: "steve_selected", state: "open", folded: true },
        ],
      },
    }),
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
            title: "准备环境_very_long_unbroken_dependency_identifier_for_mobile_overflow_check",
            goal: "安装依赖",
            project: null,
            tags: [],
            bot: "dev",
            node: null,
            node_tags: [],
            deps: [],
            reason: "steve_selected",
            warnings: [{ kind: "duplicate_key", key: "k" }, { kind: "offers_truncated", kept: 12, total: 14 }],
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
            node_tags: ["macos", "gpu-unmatched"],
            deps: ["prep"],
            reason: "steve_selected",
            warnings: [{ kind: "cycle_broken", dep: "prep" }, { kind: "future_warning_kind" }],
            state: "open",
          },
        ],
      },
    }),
    messageView({ id: "u_6", ws: "default", author: "me", text: "建个事项：修复 PR 冲突", created: now - 500 }),
    messageView({
      id: "m_offer_4",
      ws: "default",
      author: "steve",
      text: "建事项「修复 PR 冲突」前请先选一下所属项目（steve / docs）。",
      created: now - 400,
      meta: {
        origin: "u_6",
        offers: [{
          id: "o1",
          title: "修复 PR 冲突",
          goal: "修复 PR 冲突",
          project: null,
          tags: [],
          bot: null,
          node: null,
          node_tags: [],
          deps: [],
          title_fallback: true,
          project_needed: true,
          project_candidates: [
            { id: "prj_steve", name: "steve" },
            { id: "prj_docs", name: "docs" },
          ],
          state: "open",
        }],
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
    let failNextBatch = true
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
          projects: [
            { id: "prj_steve", name: "steve", description: "Steve repo", device_id: "hub", path: "/code/steve", kind: "git", worktree: true, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
            { id: "prj_docs", name: "docs", description: "Docs", device_id: "hub", path: "/docs", kind: "dir", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
          ],
          tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [],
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
        assert.equal(typeof body, "object")
        assert.equal("node_tag" in body, false, "legacy node_tag must not be sent")
        if ("node_tags" in body) assert.equal(Array.isArray(body.node_tags), true, "node_tags must be an array")
        if (Array.isArray(body.items)) {
          for (const it of body.items) {
            assert.equal("node_tag" in it, false, "legacy node_tag must not be sent in batch item")
            if ("node_tags" in it) assert.equal(Array.isArray(it.node_tags), true, "batch item node_tags must be an array")
          }
        }
        offerCalls.push({ id: msgId, body })
        if (msgId === "m_offer_batch" && Array.isArray(body.items) && failNextBatch) {
          failNextBatch = false
          return route.fulfill({
            status: 409,
            json: {
              error: "卡片「前端页面」无法派发：节点未配置事项要求的标签。",
              offer_id: "ui",
              placement: { reason: "tag", rejected: [{ reason: "tag" }] },
            },
          })
        }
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
        let originId = msgId
        messages = messages.map((m) => {
          if (m.id !== msgId) return m
          originId = m.meta?.origin || msgId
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
              const projId = "project" in req ? req.project : (o.project ?? null)
              const iv = itemView({ id: itemId, title: o.title, bot_id: botId, project_id: projId, state: { kind: "active" }, created: now, updated: now })
              items.push(iv)
              createdItems.push(iv)
              frames.push({ type: "item", op: "upsert", id: itemId, view: iv })
              return { ...o, state: "taken", item: itemId, bot: botId, project: projId, project_needed: false }
            })
          } else {
            const targetId = body.offer_id ?? curOffers.find((o) => o.state === "open")?.id
            nextOffers = curOffers.map((o) => {
              if (o.id !== targetId) return o
              const itemId = `ST-${100 + offerCalls.length * 10 + createdItems.length}`
              const botId = body.bot ?? o.bot ?? "dev"
              const projId = "project" in body ? body.project : (o.project ?? null)
              const iv = itemView({ id: itemId, title: o.title || `Offer ${msgId}`, bot_id: botId, project_id: projId, state: { kind: "active" }, created: now, updated: now })
              items.push(iv)
              createdItems.push(iv)
              frames.push({ type: "item", op: "upsert", id: itemId, view: iv })
              return { ...o, state: "taken", item: itemId, bot: botId, project: projId, project_needed: false }
            })
          }
          updatedMsg = { ...m, meta: { ...m.meta, offers: nextOffers } }
          return updatedMsg
        })
        if (updatedMsg) {
          frames.push({ type: "message", op: "upsert", id: msgId, view: updatedMsg })
        }
        const appended = []
        if (body.take && createdItems.length > 1) {
          const sumMsg = messageView({
            id: `sum_${msgId}_${rev}`,
            ws: "default",
            author: "steve",
            text: `已拆解并派发 ${createdItems.length} 项任务：${createdItems.map((x) => `${x.id}（开发 Bot）`).join("、")}。`,
            created: now + rev,
            meta: { origin: originId, reply_to: msgId, batch_items: createdItems.map((x) => x.id) },
          })
          appended.push(sumMsg)
          for (const ci of createdItems) {
            appended.push(messageView({
              id: `card_${msgId}_${ci.id}`,
              ws: "default",
              author: "steve",
              text: ci.id,
              item_id: ci.id,
              created: now + rev,
              meta: { origin: originId, reply_to: msgId, card_only: true, card: { item: ci.id, state: "run" } },
            }))
          }
        } else if (body.take && createdItems.length === 1) {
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

    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
    })
    await page.goto(base + "/")

    // 1. Multi-offer decomposition renders batch cards, preserves tags across pin->Auto toggle, renders 409 error once inside failing card, and avoids triple links/quotes.
    const batch = page.locator('[data-offer-batch="m_offer_batch"]')
    await batch.waitFor()
    // Disengage chat bottom-follow before interacting with messages above m_offer_partial (especially on 390px viewports).
    await page.locator('[data-chat-scroll]').evaluate((el) => {
      el.dispatchEvent(new WheelEvent("wheel", { deltaY: -400 }))
    })
    await batch.scrollIntoViewIfNeeded()
    assert.match(await batch.innerText(), /拆解为 2 张卡片/)
    assert.match(await page.locator('[data-offer-deps="ui"]').innerText(), /前置：后端接口/)
    assert.equal(await page.locator('[data-offer-take="api"]').isDisabled(), false)
    assert.equal(await page.locator('[data-offer-take="ui"]').isDisabled(), true, "dependent sibling cannot be taken individually while prereq is open")
    assert.match(await batch.locator('[data-offer-take="api"]').getAttribute("aria-label") || "", /后端接口/)
    assert.match(await batch.locator('[data-offer-take="ui"]').getAttribute("aria-label") || "", /前端页面/)
    assert.match(await batch.locator('[data-offer-dismiss="api"]').getAttribute("aria-label") || "", /后端接口/)
    assert.match(await batch.locator('[data-offer-dismiss="ui"]').getAttribute("aria-label") || "", /前端页面/)
    await page.locator('[data-offer-unbind-project="api"]').click()

    const nodeUi = page.locator('[data-offer-node="m_offer_batch:ui"]')
    await nodeUi.click()
    let nodeListbox = page.getByRole("listbox")
    await nodeListbox.waitFor()
    await nodeListbox.getByRole("option", { name: /Mac mini/ }).click()
    await nodeListbox.waitFor({ state: "detached" })
    // Switch back to Auto: card's `macos` & `fast` tags must still be pressed.
    await nodeUi.click()
    nodeListbox = page.getByRole("listbox")
    await nodeListbox.waitFor()
    await nodeListbox.getByRole("option", { name: /由 Steve 自动选节点/ }).click()
    await nodeListbox.waitFor({ state: "detached" })
    assert.equal(await batch.locator('[data-offer-item="ui"] [data-node-tag-chip="macos"]').getAttribute("aria-pressed"), "true")
    assert.equal(await batch.locator('[data-offer-item="ui"] [data-node-tag-chip="fast"]').getAttribute("aria-pressed"), "true")

    const postBatchErr = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_batch/offer") && r.request().method() === "POST")
    await batch.locator('[data-offer-take-all]').click()
    assert.equal((await postBatchErr).status(), 409)
    await batch.locator('[data-offer-item="ui"] [data-offer-error="m_offer_batch"]').waitFor()
    assert.equal(await batch.locator('[data-offer-item="ui"] [data-offer-error="m_offer_batch"]').count(), 1, "batch error must render inside failing card")
    assert.equal(await batch.locator('[data-offer-error="m_offer_batch"]').count(), 1, "batch error must not duplicate at batch footer")

    await nodeUi.click()
    nodeListbox = page.getByRole("listbox")
    await nodeListbox.waitFor()
    await nodeListbox.getByRole("option", { name: /Mac mini/ }).click()
    await nodeListbox.waitFor({ state: "detached" })
    const postBatch = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_batch/offer") && r.request().method() === "POST")
    await batch.locator('[data-offer-take-all]').click()
    assert.equal((await postBatch).status(), 200)
    await batch.waitFor({ state: "detached" })
    assert.equal(await page.locator('[data-msg="m_offer_batch"] [data-card-link]').count(), 0, "batch offer message must not repeat card links after batch summary/card messages exist")
    const scroller = page.locator('[data-chat-scroll]')
    const savedScrollTop = await scroller.evaluate((el) => el.scrollTop)
    const batchCardQuotesHandle = await page.waitForFunction(() => {
      const el = document.querySelector("[data-chat-scroll]")
      if (el) {
        const maxTop = Math.max(0, el.scrollHeight - el.clientHeight)
        if (Math.abs(el.scrollTop - maxTop) > 1) {
          el.scrollTop = el.scrollHeight
          el.dispatchEvent(new Event("scroll"))
        }
      }
      const quotes = Array.from(
        document.querySelectorAll('[data-msg^="card_m_offer_batch_"] [data-quote="m_offer_batch"]'),
      ).map((node) => (node instanceof HTMLElement ? node.innerText.trim() : ""))
      return quotes.length === 2 && quotes.every(Boolean) ? quotes : null
    })
    const batchCardQuotes = await batchCardQuotesHandle.jsonValue()
    assert.equal(batchCardQuotes.length, 2, `each batch card_only message must quote m_offer_batch: ${JSON.stringify(batchCardQuotes)}`)
    assert.match(batchCardQuotes[0], /Steve .* 推荐的「后端接口」/)
    assert.match(batchCardQuotes[1], /Steve .* 推荐的「前端页面」/)
    for (const qt of batchCardQuotes) {
      assert.doesNotMatch(qt, /建议拆解为后端与前端两步并行推进/)
    }
    await scroller.evaluate((el, y) => {
      el.scrollTop = y
      el.dispatchEvent(new Event("scroll"))
    }, savedScrollTop)
    assert.equal(offerCalls.length, 2)
    assert.deepEqual(offerCalls[1], {
      id: "m_offer_batch",
      body: {
        take: true,
        items: [
          { offer_id: "api", project: null },
          { offer_id: "ui", node: "mac-mini", node_tags: [] },
        ],
      },
    })

    // 1b. m_offer_partial renders all OfferWarning kinds (incl. truncated & fallback), preserves #2, updates heading, hides redundant batch buttons, and keeps pin->Auto tags incl. unmatched tags.
    const partial = page.locator('[data-offer-batch="m_offer_partial"]')
    await partial.waitFor()
    await partial.locator('[data-offer-warning="duplicate_key"]').waitFor()
    await partial.locator('[data-offer-warning="offers_truncated"]').waitFor()
    await partial.locator('[data-offer-warning="cycle_broken"]').waitFor()
    await partial.locator('[data-offer-warning="future_warning_kind"]').waitFor()
    assert.ok((await partial.locator('[data-offer-warning="future_warning_kind"]').innerText()).trim().length > 0)
    assert.equal(await partial.locator('[data-offer-take="run"]').isDisabled(), true)
    assert.equal(await partial.locator('[data-offer-deps="run"]').evaluate((el) => el.scrollWidth <= el.clientWidth + 1), true, "long dep chip must wrap cleanly without horizontal overflow")
    const disPrep = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_partial/offer") && r.request().method() === "POST")
    await partial.locator('[data-offer-dismiss="prep"]').click()
    await disPrep
    await partial.waitFor({ state: "visible" })
    assert.match(await partial.innerText(), /待处理 1 \/ 2 张卡片/)
    assert.equal(await partial.locator('[data-offer-take-all]').count(), 0, "single remaining card must hide redundant 全部派发")
    assert.equal(await partial.locator('[data-offer-dismiss-all]').count(), 0, "single remaining card must hide redundant 全部不用")
    const runItem = partial.locator('[data-offer-item="run"]')
    await runItem.waitFor()
    assert.match(await runItem.innerText(), /#2/)
    assert.match(await runItem.locator('[data-offer-deps="run"]').innerText(), /前置已不用/)
    assert.equal(await runItem.locator('[data-offer-take="run"]').isDisabled(), false)
    const unmatchedChip = runItem.locator('[data-node-tag-chip="gpu-unmatched"]')
    assert.equal(await unmatchedChip.getAttribute("aria-pressed"), "true")
    const fastChip = runItem.locator('[data-node-tag-chip="fast"]')
    assert.equal(await fastChip.getAttribute("aria-pressed"), "false")
    await fastChip.click()
    assert.equal(await fastChip.getAttribute("aria-pressed"), "true")
    // Pin then unpin on run: must keep `macos`, `gpu-unmatched`, and `fast`.
    const nodeRun = page.locator('[data-offer-node="m_offer_partial:run"]')
    await nodeRun.click()
    let lbRun = page.getByRole("listbox")
    await lbRun.waitFor()
    await lbRun.getByRole("option", { name: /Mac mini/ }).click()
    await lbRun.waitFor({ state: "detached" })
    await nodeRun.click()
    lbRun = page.getByRole("listbox")
    await lbRun.waitFor()
    await lbRun.getByRole("option", { name: /由 Steve 自动选节点/ }).click()
    await lbRun.waitFor({ state: "detached" })
    assert.equal(await runItem.locator('[data-node-tag-chip="macos"]').getAttribute("aria-pressed"), "true")
    assert.equal(await runItem.locator('[data-node-tag-chip="gpu-unmatched"]').getAttribute("aria-pressed"), "true")
    assert.equal(await runItem.locator('[data-node-tag-chip="fast"]').getAttribute("aria-pressed"), "true")
    const takeRun = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_partial/offer") && r.request().method() === "POST")
    await runItem.locator('[data-offer-take="run"]').click()
    await takeRun
    await partial.waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 4)
    assert.deepEqual(offerCalls[2], { id: "m_offer_partial", body: { take: false, offer_id: "prep" } })
    assert.deepEqual(offerCalls[3], { id: "m_offer_partial", body: { take: true, offer_id: "run", node_tags: ["macos", "gpu-unmatched", "fast"] } })

    await page.locator('[data-chat-scroll]').evaluate((el) => {
      el.dispatchEvent(new WheelEvent("wheel", { deltaY: -800 }))
      el.scrollTop = 0
      el.dispatchEvent(new Event("scroll"))
    })

    // 1c. Older folded multi-card batch renders collapsed and expands when clicked.
    const foldedBatchBtn = page.locator('[data-offer-folded="m_offer_old_batch"]')
    await foldedBatchBtn.waitFor()
    assert.match(await foldedBatchBtn.innerText(), /之前提议过 2 张卡片：历史步骤一 等/)
    assert.equal(await page.locator('[data-offer-batch="m_offer_old_batch"]').count(), 0)
    await foldedBatchBtn.click()
    await page.locator('[data-offer-batch="m_offer_old_batch"]').waitFor()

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
    assert.equal(offerCalls.length, 5)
    assert.deepEqual(offerCalls[4], { id: "m_offer_1", body: { take: true, offer_id: "o1" } })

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
    assert.equal(offerCalls.length, 7)
    assert.deepEqual(offerCalls[5], { id: "m_offer_2", body: { take: true, offer_id: "o1", bot: "bot_doc" } })
    assert.deepEqual(offerCalls[6], { id: "m_offer_2", body: { take: true, offer_id: "o1", bot: "bot_doc" } })

    const scrollVirtualizedTo = async (selector) => {
      const deadline = Date.now() + 10_000
      while (Date.now() < deadline) {
        const status = await page.evaluate((sel) => {
          const scrollerEl = document.querySelector("[data-chat-scroll]")
          if (!scrollerEl) return "missing"
          const target = document.querySelector(sel)
          if (target) {
            const sr = scrollerEl.getBoundingClientRect()
            const tr = target.getBoundingClientRect()
            const visible = tr.height > 0 && tr.bottom > sr.top + 8 && tr.top < sr.bottom - 8
            if (visible) return "ready"
            scrollerEl.scrollTop = Math.max(0, scrollerEl.scrollTop + (tr.top - sr.top) - Math.floor(sr.height / 3))
            scrollerEl.dispatchEvent(new Event("scroll"))
            return "centering"
          }
          const maxTop = Math.max(0, scrollerEl.scrollHeight - scrollerEl.clientHeight)
          if (scrollerEl.scrollTop >= maxTop - 1) {
            scrollerEl.scrollTop = 0
          } else {
            const step = Math.max(120, Math.floor(scrollerEl.clientHeight * 0.35))
            scrollerEl.scrollTop = Math.min(maxTop, scrollerEl.scrollTop + step)
          }
          scrollerEl.dispatchEvent(new Event("scroll"))
          return "scanning"
        }, selector)
        await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
        if (status === "ready") {
          const stillMounted = await page.evaluate((sel) => Boolean(document.querySelector(sel)), selector)
          if (stillMounted) return
        }
      }
      throw new Error(`Timed out scrolling virtualized chat to ${selector}`)
    }

    // 4. Rejected Steve choice surfaces the real rejection reason, blocks take until owner switches Bot.
    await scrollVirtualizedTo('[data-offer-bot="m_offer_3"]')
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
    assert.equal(offerCalls.length, 8)
    assert.deepEqual(offerCalls[7], { id: "m_offer_3", body: { take: true, offer_id: "o1", bot: "steve" } })

    // 5. Pre-creation project_needed OFFER card surfaces fallback title badge and blocks take until project selected.
    await scrollVirtualizedTo('[data-offer="m_offer_4"]')
    const offer4 = page.locator('[data-offer="m_offer_4"]')
    await offer4.waitFor()
    await offer4.locator('[data-title-fallback]').waitFor()
    assert.equal(await offer4.locator('[data-offer-take]').isDisabled(), true)
    const proj4 = page.locator('[data-offer-project="m_offer_4"]')
    await proj4.click()
    const listbox4 = page.getByRole("listbox")
    await listbox4.waitFor()
    assert.match(await listbox4.innerText(), /暂不关联项目/)
    await listbox4.getByRole("option", { name: "steve" }).click()
    await listbox4.waitFor({ state: "detached" })
    assert.equal(await offer4.locator('[data-offer-take]').isDisabled(), false)
    const post4 = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_4/offer") && r.request().method() === "POST")
    await offer4.locator('[data-offer-take]').click()
    assert.equal((await post4).status(), 200)
    await offer4.waitFor({ state: "detached" })
    assert.equal(offerCalls.length, 9)
    assert.deepEqual(offerCalls[8], { id: "m_offer_4", body: { take: true, offer_id: "o1", project: "prj_steve" } })

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `no horizontal overflow at ${width}px`)
    await page.close()
  }

  // Fallback project picker excludes archived projects from st.projects when project_candidates is empty.
  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 860 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })
    const fallbackProjectsMessages = [
      messageView({ id: "u_fb", ws: "default", author: "me", text: "兜底项目列表过滤归档", created: now - 5_000 }),
      messageView({
        id: "m_offer_5",
        ws: "default",
        author: "steve",
        text: "请选择项目。",
        created: now - 1_000,
        meta: {
          origin: "u_fb",
          offers: [{
            id: "o1",
            title: "兜底项目选择",
            goal: "兜底项目选择",
            project: null,
            tags: [],
            bot: null,
            node: null,
            node_tags: [],
            deps: [],
            project_needed: true,
            project_candidates: [],
            state: "open",
          }],
        },
      }),
    ]
    await page.route("**/*", async (route) => {
      const u = new URL(route.request().url())
      if (u.origin !== base) return route.abort()
      if (u.pathname === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "fixture", api: 2, login: { token: false, oidc: false } } })
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = u.pathname
      if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })
      if (p === "/api/shell") return route.fulfill({
        json: {
          modules: { feishuRegistration: false },
          version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws],
          bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })),
          projects: [
            { id: "prj_steve", name: "steve", description: "Steve repo", device_id: "hub", path: "/code/steve", kind: "git", worktree: true, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
            { id: "prj_docs", name: "docs", description: "Docs", device_id: "hub", path: "/docs", kind: "dir", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
            { id: "prj_archived", name: "legacy-archived", description: "Archived", device_id: "hub", path: "/old", kind: "git", worktree: true, default_bot: null, release: null, archived: true, created: 0, updated: 0 },
          ],
          tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes,
        },
      })
      if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/dispatch-nodes") return route.fulfill({ json: dispatchNodes })
      if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: [], session: [], decision: [], message: pageResponse(fallbackProjectsMessages, 1, null) }, { rev: 1, cursor: "fixture:1" }) })
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") return route.fulfill({ json: viewsResponse([], 1) })
      if (p === "/api/views/page") return route.fulfill({ json: pageResponse([], 1, null) })
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      return route.fulfill({ status: 200, json: {} })
    })
    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
    })
    await page.goto(base + "/")
    await page.locator('[data-offer="m_offer_5"]').waitFor()
    await page.locator('[data-offer-project="m_offer_5"]').click()
    const listbox5 = page.getByRole("listbox")
    await listbox5.waitFor()
    const listbox5Text = await listbox5.innerText()
    assert.match(listbox5Text, /steve/)
    assert.match(listbox5Text, /docs/)
    assert.match(listbox5Text, /暂不关联项目/)
    assert.doesNotMatch(listbox5Text, /legacy-archived/)
    await listbox5.getByRole("option", { name: "docs" }).click()
    await listbox5.waitFor({ state: "detached" })
    await page.close()
  }

  // Single-Node (local only, no tags) hides redundant NodeTargetPicker on offers.
  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 860 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })
    const singleNodeMessages = [
      messageView({ id: "u_single", ws: "default", author: "me", text: "单节点不用选机器", created: now - 5_000 }),
      messageView({
        id: "m_offer_single",
        ws: "default",
        author: "steve",
        text: "只在本机执行即可。",
        created: now - 1_000,
        meta: {
          origin: "u_single",
          offers: [{ id: "o1", title: "单节点任务", goal: "在本机完成", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "only_eligible", state: "open" }],
        },
      }),
    ]
    await page.route("**/*", async (route) => {
      const u = new URL(route.request().url())
      if (u.origin !== base) return route.abort()
      if (u.pathname === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "fixture", api: 2, login: { token: false, oidc: false } } })
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = u.pathname
      if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })
      if (p === "/api/shell") return route.fulfill({ json: { modules: { feishuRegistration: false }, version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })), projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes } })
      if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/dispatch-nodes") return route.fulfill({ json: { nodes: [{ id: "local", name: "Hub 本机", local: true, online: true, tags: [], active_sessions: 0, max_sessions: 8, load_per_cpu: 0.1 }], tags: [] } })
      if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: [], session: [], decision: [], message: pageResponse(singleNodeMessages, 1, null) }, { rev: 1, cursor: "fixture:1" }) })
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") return route.fulfill({ json: viewsResponse([], 1) })
      if (p === "/api/views/page") return route.fulfill({ json: pageResponse([], 1, null) })
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      const parkMatch = /^\/api\/thread\/([^/]+)\/offer$/.exec(p)
      if (parkMatch && route.request().method() === "POST") {
        const msgId = decodeURIComponent(parkMatch[1])
        const body = route.request().postDataJSON()
        assert.deepEqual(body, { take: false, park: true, offer_id: "o1" })
        const updated = messageView({
          ...singleNodeMessages[1],
          meta: {
            ...singleNodeMessages[1].meta,
            offers: [{ ...singleNodeMessages[1].meta.offers[0], state: "parked", proposal_id: "prop_parked_1" }],
          },
        })
        publish(patchFrame([{ type: "message", op: "upsert", id: msgId, view: updated }], 2))
        return route.fulfill({ json: { proposal_ids: ["prop_parked_1"] } })
      }
      return route.fulfill({ status: 200, json: {} })
    })
    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
    })
    await page.goto(base + "/")
    await page.locator('[data-offer="m_offer_single"]').waitFor()
    assert.equal(await page.locator('[data-offer="m_offer_single"] [data-node-picker]').count(), 0, "single-node setup without tags must hide redundant Node picker")
    const parkReq = page.waitForResponse((r) => r.url().endsWith("/api/thread/m_offer_single/offer") && r.request().method() === "POST")
    await page.locator('[data-offer="m_offer_single"] [data-offer-park]').click()
    await parkReq
    await page.locator('[data-offer-parked="o1"]').waitFor()
    assert.equal(await page.locator('[data-offer-parked="o1"] a').getAttribute("href"), "#/proposals/prop_parked_1")
    await page.close()
  }

  // Relocated flow-back cards quoting a proactive offer message show the offer title (not Steve's opening text) and jump back on click; direct items still quote user text.
  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 700 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })
    const relocItems = [
      itemView({ id: "ST-90", title: "排查线上告警", bot_id: "dev", project_id: null, state: { kind: "active" }, created: now - 55_000, updated: now - 10_000 }),
      itemView({ id: "ST-91", title: "直接修一下登录", bot_id: "dev", project_id: null, state: { kind: "active" }, created: now - 40_000, updated: now - 5_000 }),
    ]
    const relocMessages = [
      messageView({ id: "u_greet", ws: "default", author: "me", text: "hi", created: now - 60_000 }),
      messageView({
        id: "m_offer_reloc",
        ws: "default",
        author: "steve",
        text: "你好，有什么可以帮你的？",
        created: now - 55_000,
        meta: {
          origin: "u_greet",
          offers: [{ id: "o_alert", title: "排查线上告警", goal: "检查告警原因", project: null, tags: [], bot: "dev", node: null, node_tags: [], deps: [], reason: "steve_selected", state: "taken", item: "ST-90" }],
        },
      }),
      messageView({ id: "u_direct", ws: "default", author: "me", text: "直接修一下登录", created: now - 45_000 }),
      messageView({ id: "m_gap_1", ws: "default", author: "steve", text: "中间消息 1", created: now - 40_000 }),
      messageView({ id: "m_gap_2", ws: "default", author: "me", text: "中间消息 2", created: now - 35_000 }),
      messageView({ id: "m_gap_3", ws: "default", author: "steve", text: "中间消息 3", created: now - 30_000 }),
      messageView({
        id: "m_moved_offer",
        ws: "default",
        author: "steve",
        text: "ST-90 交付了：已定位原因",
        item_id: "ST-90",
        created: now - 20_000,
        meta: {
          origin: "u_greet",
          reply_to: "m_offer_reloc",
          card_only: true,
          card: { item: "ST-90", state: "deliver", at: now - 20_000, delivery: { text: "已定位原因", full: false, at: now - 20_000 } },
        },
      }),
      messageView({
        id: "m_moved_direct",
        ws: "default",
        author: "steve",
        text: "ST-91",
        item_id: "ST-91",
        created: now - 10_000,
        meta: {
          origin: "u_direct",
          reply_to: "u_direct",
          card_only: true,
          card: { item: "ST-91", state: "run", at: now - 10_000 },
        },
      }),
    ]
    await page.route("**/*", async (route) => {
      const u = new URL(route.request().url())
      if (u.origin !== base) return route.abort()
      if (u.pathname === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "fixture", api: 2, login: { token: false, oidc: false } } })
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = u.pathname
      if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })
      if (p === "/api/shell") return route.fulfill({ json: { modules: { feishuRegistration: false }, version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })), projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes } })
      if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/dispatch-nodes") return route.fulfill({ json: dispatchNodes })
      if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: relocItems, session: [], decision: [], message: pageResponse(relocMessages, 1, null) }, { rev: 1, cursor: "fixture:1" }) })
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") return route.fulfill({ json: viewsResponse(relocItems, 1) })
      if (p === "/api/views/page") return route.fulfill({ json: pageResponse(relocItems, 1, null) })
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      return route.fulfill({ status: 200, json: {} })
    })
    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-chat-rail", "0")
      localStorage.setItem("steve-onboarded", "1")
    })
    await page.goto(base + "/")
    const offerQuote = page.locator('[data-msg="m_moved_offer"] [data-quote="m_offer_reloc"]')
    await offerQuote.waitFor()
    const offerQuoteText = await offerQuote.innerText()
    assert.match(offerQuoteText, /Steve .* 推荐的「排查线上告警」/)
    assert.doesNotMatch(offerQuoteText, /\bhi\b|有什么可以帮你/)

    const directQuote = page.locator('[data-msg="m_moved_direct"] [data-quote="u_direct"]')
    await directQuote.waitFor()
    assert.match(await directQuote.innerText(), /你 .* 说的「直接修一下登录」/)

    await offerQuote.click()
    await page.locator('[data-msg="m_offer_reloc"][data-flash]').waitFor()
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["offer preview reason", "disabled bots excluded", "default auto take", "switch target bot override", "unassigned preview fallback", "multi-offer batch & node/project override", "project_needed picker", "relocated offer quote head", "1280/390px"] }))
} finally {
  for (const c of sseClients) c.destroy()
  sse.close()
  await browser.close()
}
