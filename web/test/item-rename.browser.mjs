// Browser smoke for fallback-title indicators and item rename entry points (#671).
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { pageResponse, patchFrame, snapshotViews, viewsResponse, itemView } from "./fixtures/wire-views.ts"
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
]
const projects = [
  { id: "prj_steve", name: "steve", description: "Steve repo", device_id: "hub", path: "/code/steve", kind: "git", worktree: true, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
]

function makeDetail(item) {
  return {
    id: item.id,
    no: item.no,
    title: item.title,
    title_fallback: !!item.title_fallback,
    bot_id: item.bot_id ?? "steve",
    project_id: item.project_id ?? null,
    phase: "active",
    cycle: 1,
    revision: 1,
    delivery_revision: 1,
    priority: item.priority,
    star: false,
    archived: false,
    due: null,
    snooze: null,
    accept_mode: "inherit",
    design_gate: false,
    source: ["对话", "chat"],
    created: item.created,
    updated: item.updated,
    goals: [item.title],
    goalsList: [{ version: 1, text: item.title, created: item.created }],
    plan: [],
    planRounds: [],
    timeline: [],
    artifacts: [],
    annotations: [],
    decisions: [],
    dependents: [],
    sessions: [],
    tags: [],
    deps: [],
    parent: null,
  }
}

const errors = []
try {
  for (const width of [1280, 390]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 860 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })

    let items = [
      itemView({
        id: "ST-263",
        no: 263,
        title: "0.18 的事项页和会话页降噪以后虽然简洁了，但有两个问题",
        title_fallback: true,
        bot_id: "steve",
        project_id: "prj_steve",
        source: "chat",
        state: { kind: "active" },
        created: now - 30_000,
        updated: now - 20_000,
      }),
      itemView({
        id: "ST-254",
        no: 254,
        title: "接手 GitHub #706（对话页：平台标签、IM 式会话页）",
        title_fallback: true,
        bot_id: "steve",
        project_id: "prj_steve",
        source: "chat",
        state: { kind: "active" },
        created: now - 25_000,
        updated: now - 15_000,
      }),
      itemView({
        id: "ST-255",
        no: 255,
        title: "Web 主色从蓝改成墨黑（主人 11-30 拍板）",
        title_fallback: true,
        bot_id: "steve",
        project_id: "prj_steve",
        source: "chat",
        state: { kind: "active" },
        created: now - 20_000,
        updated: now - 10_000,
      }),
    ]
    const patchCalls = []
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
          projects, tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes: [],
        } })
      }
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/dispatch-nodes") return route.fulfill({ json: { nodes: [], tags: [] } })
      if (p === "/api/snapshot") {
        return route.fulfill({ json: snapshotViews({ item: items, session: [], decision: [], message: pageResponse([], rev, null) }, { rev, cursor: `fixture:${rev}` }) })
      }
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") {
        const kind = u.searchParams.get("kind") || "item"
        const idsParam = u.searchParams.get("ids")
        const wanted = idsParam ? new Set(idsParam.split(",")) : null
        const baseList = kind === "item" ? items : []
        const list = wanted ? baseList.filter((x) => wanted.has(x.id)) : baseList
        return route.fulfill({ json: viewsResponse(list, rev) })
      }
      if (p === "/api/views/page") {
        const kind = u.searchParams.get("kind") || "item"
        return route.fulfill({ json: pageResponse(kind === "item" ? items : [], rev, null) })
      }
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/runtimes") return route.fulfill({ json: [] })
      if (p === "/api/nodes") return route.fulfill({ json: { nodes: [] } })
      if (p === "/api/bot-teams") return route.fulfill({ json: { default: null, editable: true, teams: [] } })
      if (p === "/api/hub-metadata") return route.fulfill({ status: 404, json: {} })
      if (p.startsWith("/api/stats/")) return route.fulfill({ status: 404, json: {} })
      const detMatch = /^\/api\/items\/([^/]+)$/.exec(p)
      if (detMatch && method === "GET") {
        const item = items.find((x) => x.id === decodeURIComponent(detMatch[1]))
        if (!item) return route.fulfill({ status: 404, json: { error: "not found" } })
        return route.fulfill({ json: makeDetail(item) })
      }
      if (detMatch && method === "PATCH") {
        const itemId = decodeURIComponent(detMatch[1])
        const body = route.request().postDataJSON()
        patchCalls.push({ id: itemId, body })
        rev += 1
        let nextItem = null
        items = items.map((x) => {
          if (x.id !== itemId) return x
          nextItem = { ...x, ...(body.title ? { title: body.title, title_fallback: false } : {}), updated: now }
          return nextItem
        })
        if (nextItem) {
          publish(patchFrame([{ type: "item", op: "upsert", id: itemId, view: nextItem }], rev))
        }
        return route.fulfill({ json: { ok: true }, headers: { "x-steve-rev": String(rev) } })
      }
      if (/^\/api\/items\/[^/]+\/(workflow|git|dependency-wait)$/.exec(p)) {
        return route.fulfill({ json: p.endsWith("/workflow") ? { run: null, steps: [] } : p.endsWith("/git") ? { available: false } : null })
      }
      return route.fulfill({ status: 200, json: {} })
    })

    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-onboarded", "1")
    })

    // 1. Item list row shows [data-title-fallback] pill for fallback-titled conversation items.
    await page.goto(base + "/#/items")
    const row263 = page.locator('[data-item-row="ST-263"]')
    await row263.waitFor()
    await row263.locator('[data-title-fallback]').waitFor()

    // 2. Rename via inline pencil button [data-edit-title] and save button [data-title-save], clearing fallback badge.
    await page.goto(base + "/#/items/ST-263")
    await page.locator('[data-title]').waitFor()
    await page.locator('[data-title-fallback]').waitFor()
    await page.locator('[data-edit-title]').click()
    const input1 = page.locator('[data-title-input]')
    await input1.waitFor()
    await input1.fill("优化 0.18 事项页与会话页细节")
    const patch1 = page.waitForResponse((r) => r.url().endsWith("/api/items/ST-263") && r.request().method() === "PATCH")
    await page.locator('[data-title-save]').click()
    assert.equal((await patch1).status(), 200)
    assert.equal(await page.locator('[data-title]').innerText(), "优化 0.18 事项页与会话页细节")
    await page.locator('[data-title-fallback]').waitFor({ state: "detached" })

    // 3. Rename via More (...) menu [data-item-rename] must keep input open without dropdown-blur dismissal, saving on Enter.
    await page.goto(base + "/#/items/ST-254")
    await page.locator('[data-title]').waitFor()
    await page.locator('[data-item-more]').click()
    await page.locator('[data-item-rename]').click()
    const input2 = page.locator('[data-title-input]')
    await input2.waitFor()
    await input2.fill("接手 #706 对话页 IM 改造")
    const patch2 = page.waitForResponse((r) => r.url().endsWith("/api/items/ST-254") && r.request().method() === "PATCH")
    await input2.press("Enter")
    assert.equal((await patch2).status(), 200)
    assert.equal(await page.locator('[data-title]').innerText(), "接手 #706 对话页 IM 改造")
    await page.locator('[data-title-fallback]').waitFor({ state: "detached" })

    // 4. Clicking the [data-title-fallback] badge opens rename input; Escape cancels without PATCH.
    await page.goto(base + "/#/items/ST-255")
    await page.locator('[data-title-fallback]').click()
    const input3 = page.locator('[data-title-input]')
    await input3.waitFor()
    await input3.press("Escape")
    await input3.waitFor({ state: "detached" })
    assert.equal(patchCalls.length, 2)

    // 5. Confirming an unchanged fallback title clears title_fallback via PATCH; once cleared, unchanged save is a no-op.
    await page.locator('[data-title-fallback]').click()
    const input4 = page.locator('[data-title-input]')
    await input4.waitFor()
    const patch3 = page.waitForResponse((r) => r.url().endsWith("/api/items/ST-255") && r.request().method() === "PATCH")
    await page.locator('[data-title-save]').click()
    assert.equal((await patch3).status(), 200)
    await page.locator('[data-title-fallback]').waitFor({ state: "detached" })
    await page.locator('[data-edit-title]').click()
    const input5 = page.locator('[data-title-input]')
    await input5.waitFor()
    await page.locator('[data-title-save]').click()
    await input5.waitFor({ state: "detached" })
    assert.equal(patchCalls.length, 3)
    assert.deepEqual(patchCalls, [
      { id: "ST-263", body: { title: "优化 0.18 事项页与会话页细节" } },
      { id: "ST-254", body: { title: "接手 #706 对话页 IM 改造" } },
      { id: "ST-255", body: { title: "Web 主色从蓝改成墨黑（主人 11-30 拍板）" } },
    ])

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `no horizontal overflow at ${width}px`)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["row fallback badge", "inline edit pencil + save", "dropdown rename + Enter", "fallback pill opens editor + Escape cancels", "confirm unchanged fallback title clears badge", "1280/390px"] }))
} finally {
  for (const c of sseClients) c.destroy()
  sse.close()
  await browser.close()
}
