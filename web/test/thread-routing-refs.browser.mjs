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
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前后端实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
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
    itemView({ id: "ST-270", title: "提议池设计", bot_id: "dev", state: { kind: "active" }, relations_count: 2, created: now - 60_000, updated: now - 10_000 }),
    itemView({ id: "ST-282", title: "会话隔离设计", bot_id: "dev", state: { kind: "active" }, relations_count: 1, created: now - 55_000, updated: now - 10_000 }),
  ]

  const relationsByItem = {
    "ST-270": [
      { item_id: "ST-282", kind: "relates", source: "user" },
      { item_id: "ST-251", kind: "from", source: "user" },
    ],
    "ST-282": [
      { item_id: "ST-270", kind: "relates", source: "user" },
    ],
  }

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

  return { items, messages, relationsByItem }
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

    const relationsOf = (id) => (state.relationsByItem[id] ??= [])
    const syncCount = (id) => {
      const iv = state.items.find((x) => x.id === id)
      if (!iv) return
      const nonBlocks = relationsOf(id).filter((r) => r.kind !== "blocks")
      const depSet = new Set(iv.deps ?? [])
      iv.relations_count = depSet.size + nonBlocks.length
    }
    const upsertRel = (id, entry) => {
      const list = relationsOf(id)
      const idx = list.findIndex((r) => r.item_id === entry.item_id && r.kind === entry.kind)
      if (idx >= 0) list[idx] = { ...list[idx], ...entry }
      else list.push(entry)
    }
    const dropRel = (id, target, kind) => {
      state.relationsByItem[id] = relationsOf(id).filter((r) => !(r.item_id === target && r.kind === kind))
      if (kind === "blocks") {
        const iv = state.items.find((x) => x.id === id)
        if (iv) iv.deps = (iv.deps ?? []).filter((d) => d !== target)
      }
    }
    const addEdge = (id, target, kind, reason) => {
      const entry = { item_id: target, kind, source: "user", ...(reason ? { reason } : {}) }
      if (kind === "blocks") {
        const iv = state.items.find((x) => x.id === id)
        if (iv) iv.deps = [...new Set([...(iv.deps ?? []), target])]
        upsertRel(id, entry)
      } else if (kind === "relates") {
        upsertRel(id, entry)
        upsertRel(target, { item_id: id, kind: "relates", source: "user", ...(reason ? { reason } : {}) })
      } else {
        upsertRel(id, entry)
      }
      syncCount(id)
      syncCount(target)
    }
    const removeEdge = (id, target, kind, direction) => {
      const [sub, obj] = direction === "incoming" ? [target, id] : [id, target]
      if (kind === "relates") {
        dropRel(sub, obj, "relates")
        dropRel(obj, sub, "relates")
      } else {
        dropRel(sub, obj, kind)
      }
      syncCount(sub)
      syncCount(obj)
      return [sub, obj]
    }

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
          const newItem = itemView({ id: "ST-290", title: "为 ST-261 新建事项", bot_id: "dev", state: { kind: "active" }, deps: ["ST-270"], created: now, updated: now })
          state.items.push(newItem)
          addEdge("ST-290", "ST-270", "blocks", "downstream")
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

      const wfMatch = p.match(/^\/api\/items\/([^/]+)\/workflow$/)
      if (wfMatch) return route.fulfill({ json: { run: null } })

      const gitMatch = p.match(/^\/api\/items\/([^/]+)\/git$/)
      if (gitMatch) {
        return route.fulfill({
          json: {
            status: "no_workspace",
            branch: null,
            base: null,
            worktree: null,
            head: null,
            dirty: false,
            dirty_files: 0,
            merged: false,
            commits: [],
            total_commits: 0,
            omitted_commits: 0,
            files: [],
            total_files: 0,
            omitted_files: 0,
            total_added: 0,
            total_removed: 0,
            truncated: false,
          },
        })
      }

      const relCollectionMatch = p.match(/^\/api\/items\/([^/]+)\/relations$/)
      if (relCollectionMatch && method === "POST") {
        const id = decodeURIComponent(relCollectionMatch[1])
        const body = route.request().postDataJSON()
        relationCalls.push({ op: "add", id, body })
        addEdge(id, body.target, body.kind, body.reason)
        rev += 1
        const ops = [id, body.target].flatMap((x) => {
          const iv = state.items.find((i) => i.id === x)
          return iv ? [{ type: "item", op: "upsert", id: x, view: iv }] : []
        })
        publish(patchFrame(ops, rev))
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true } })
      }

      const relTargetMatch = p.match(/^\/api\/items\/([^/]+)\/relations\/([^/]+)$/)
      if (relTargetMatch && method === "PATCH") {
        const id = decodeURIComponent(relTargetMatch[1])
        const target = decodeURIComponent(relTargetMatch[2])
        const body = route.request().postDataJSON()
        relationCalls.push({ op: "retype", id, target, body })
        const direction = body.direction ?? "outgoing"
        removeEdge(id, target, body.from_kind, direction)
        if (direction === "incoming" && body.from_kind === "blocks") {
          if (body.to_kind === "from") {
            addEdge(target, id, "from", body.reason)
          } else if (body.to_kind === "blocks") {
            addEdge(id, target, "blocks", body.reason)
          } else {
            addEdge(target, id, "relates", body.reason)
          }
        } else {
          addEdge(id, target, body.to_kind, body.reason)
        }
        rev += 1
        const ops = [id, target].flatMap((x) => {
          const iv = state.items.find((i) => i.id === x)
          return iv ? [{ type: "item", op: "upsert", id: x, view: iv }] : []
        })
        publish(patchFrame(ops, rev))
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true } })
      }

      if (relTargetMatch && method === "DELETE") {
        const id = decodeURIComponent(relTargetMatch[1])
        const target = decodeURIComponent(relTargetMatch[2])
        const kind = u.searchParams.get("kind") ?? "relates"
        const direction = u.searchParams.get("direction") ?? "outgoing"
        relationCalls.push({ op: "remove", id, target, kind, direction })
        removeEdge(id, target, kind, direction)
        rev += 1
        const ops = [id, target].flatMap((x) => {
          const iv = state.items.find((i) => i.id === x)
          return iv ? [{ type: "item", op: "upsert", id: x, view: iv }] : []
        })
        publish(patchFrame(ops, rev))
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(rev) }, json: { ok: true } })
      }

      const itemDetailMatch = p.match(/^\/api\/items\/([^/]+)$/)
      if (itemDetailMatch && method === "GET") {
        const id = decodeURIComponent(itemDetailMatch[1])
        const iv = state.items.find((x) => x.id === id)
        if (iv) {
          return route.fulfill({
            json: {
              id,
              source: ["对话", "chat"],
              cwd: null,
              branch: null,
              plan: [],
              goalsList: [{ version: 1, text: iv.title, created: now - 30_000 }],
              planRounds: [],
              timeline: [{ id: 1, ts: now - 30_000, actor: "steve", kind: "sys", text: "建立事项", session_id: null }],
              artifacts: [],
              decisions: [],
              dependents: state.items.filter((x) => (x.deps ?? []).includes(id)).map((x) => x.id),
              relations: relationsOf(id),
              annotations: [],
            },
          })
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

    // 1. `@` item picker includes archived items (Must-Fix #7), uses affectUI Select for role, sends `refs`, renders localized badge
    const ta = page.locator("[data-composer='chat'] textarea")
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
    ])

    // 2. Render OfferRelations, CycleReopenCards (interactive Undo), CancelledRouteCards (interactive Reopen/CreateNew), and SupplementSummaries
    await page.locator('[data-supplement-summary="ST-270"] [data-supplement-timeline="ST-270"]').waitFor()
    await page.evaluate(() => {
      let sc = document.querySelector("[data-chat-messages]")
      while (sc && sc.scrollHeight <= sc.clientHeight) sc = sc.parentElement
      if (sc) sc.scrollTop = 0
    })
    await page.locator('[data-offer-relations]').waitFor()
    await page.locator('[data-cycle-reopen="ST-251"] [data-cycle-reopen-timeline="ST-251"]').waitFor()

    await page.locator('[data-cycle-reopen-undo="ST-251"]').click()
    await page.locator('[data-cycle-reopen="ST-251"][data-cycle-reopen-state="undone"]').waitFor()

    await page.locator('[data-cancelled-reopen="ST-260"]').click()
    await page.locator('[data-cancelled-route="ST-260"][data-cancelled-route-state="reopened"]').waitFor()

    await page.locator('[data-cancelled-create="ST-261"]').click()
    await page.locator('[data-cancelled-route="ST-261"][data-cancelled-route-state="created_new"]').waitFor()
    assert.deepEqual(routeActions, [
      { msgId: "m_reopen", item_id: "ST-251", action: "undo_reopen" },
      { msgId: "m_cancel_1", item_id: "ST-260", action: "reopen" },
      { msgId: "m_cancel_1", item_id: "ST-261", action: "create_new" },
    ])

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)

    // 3. DepsWorkbenchPane (PR 3): 4 relation sections, cancelled items allowed for relates/from only,
    // affectUI <Select> retype preserving orientation for incoming `dependents` -> `from`, and remove relation.
    await page.goto(base + "/#/items/ST-270")
    await page.locator('[data-workbench-launch="deps"]:visible, [data-mobile-item-tabs] [data-seg="deps"]:visible, [data-workbench-tab="deps"]:visible').first().click()
    await page.locator("[data-workbench-deps]").waitFor()

    for (const sec of ["blocks", "dependents", "relates", "from"]) {
      await page.locator(`[data-deps-section="${sec}"]`).waitFor()
    }
    await page.locator('[data-relation-row="dependents:ST-290"]').waitFor()
    await page.locator('[data-relation-row="relates:ST-282"]').waitFor()
    await page.locator('[data-relation-row="from:ST-251"]').waitFor()

    // Cancelled item ST-261 is excluded from `blocks`, selectable in `relates` and `from`
    await page.locator("[data-add-dep]").click()
    await page.locator('[data-dep-opt="ST-282"]').waitFor()
    assert.equal(await page.locator('[data-dep-opt="ST-261"]').count(), 0)
    await page.keyboard.press("Escape")

    await page.locator("[data-add-relates]").click()
    await page.locator('[data-relates-opt="ST-261"]').waitFor()
    await page.keyboard.press("Escape")

    await page.locator("[data-add-from]").click()
    await page.locator('[data-from-opt="ST-261"]').click()
    await page.locator('[data-relation-row="from:ST-261"]').waitFor()

    // Outgoing relates -> blocks via affectUI <Select>
    const retypeOut = page.locator('[data-relation-retype="relates:ST-282"]')
    assert.equal(await retypeOut.evaluate((el) => el.tagName), "BUTTON")
    await retypeOut.click()
    await page.getByRole("option", { name: "前置依赖" }).click()
    await page.locator('[data-relation-row="blocks:ST-282"]').waitFor()

    // Incoming dependent (ST-290 depends on ST-270) -> from preserves direction (`ST-290 from ST-270`, NOT added to ST-270's `from`)
    const retypeIn = page.locator('[data-relation-retype="dependents:ST-290"]')
    await retypeIn.click()
    await page.getByRole("option", { name: "来源" }).click()
    await page.locator('[data-relation-row="dependents:ST-290"]').waitFor({ state: "detached" })
    assert.equal(await page.locator('[data-relation-row="from:ST-290"]').count(), 0)

    // Remove added `from:ST-261`
    await page.locator('[data-relation-row="from:ST-261"]').hover()
    await page.locator('[data-relation-remove="from:ST-261"]').click({ force: true })
    await page.locator('[data-relation-row="from:ST-261"]').waitFor({ state: "detached" })

    assert.deepEqual(relationCalls, [
      { op: "add", id: "ST-270", body: { target: "ST-261", kind: "from" } },
      { op: "retype", id: "ST-270", target: "ST-282", body: { from_kind: "relates", to_kind: "blocks", direction: "outgoing" } },
      { op: "retype", id: "ST-270", target: "ST-290", body: { from_kind: "blocks", to_kind: "from", direction: "incoming" } },
      { op: "remove", id: "ST-270", target: "ST-261", kind: "from", direction: "outgoing" },
    ])
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, test: "thread-routing-refs", viewports: [1280, 390] }))
} finally {
  sse.close()
  await browser.close()
}
